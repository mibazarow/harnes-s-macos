//! Skills and MCP config readers plus scheduler helpers. Shared formats with Swift:
//! `config/skills/<name>/SKILL.md`, `config/mcp.json`, `config/workspaces.json`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub path: String,
    pub title: String,
    pub allowed_tools: Vec<String>,
}

pub struct SkillsService;

impl SkillsService {
    fn scan(root: &Path) -> Vec<SkillInfo> {
        let mut result = Vec::new();
        let Ok(entries) = std::fs::read_dir(root) else { return result };
        for entry in entries.flatten() {
            let manifest = entry.path().join("SKILL.md");
            if !manifest.exists() { continue; }
            let text = std::fs::read_to_string(&manifest).unwrap_or_default();
            let mut title = entry.file_name().to_string_lossy().to_string();
            let mut allowed = Vec::new();
            let mut in_front = false;
            for line in text.lines() {
                if line.trim() == "---" { in_front = !in_front; continue; }
                if in_front {
                    if let Some(value) = line.strip_prefix("name:") { title = value.trim().to_string(); }
                    if let Some(value) = line.strip_prefix("allowed-tools:") {
                        allowed = value.trim().trim_matches(['[', ']']).split(',')
                            .map(|item| item.trim().to_string()).filter(|item| !item.is_empty()).collect();
                    }
                }
            }
            result.push(SkillInfo {
                name: entry.file_name().to_string_lossy().to_string(),
                path: manifest.to_string_lossy().to_string(),
                title,
                allowed_tools: allowed,
            });
        }
        result
    }

    pub fn list(data_dir: &Path) -> Vec<SkillInfo> {
        let mut result = Self::scan(&data_dir.join("config/skills"));
        result.sort_by(|a, b| a.name.cmp(&b.name));
        result
    }

    /// Config skills plus project skills discovered from `.agents/skills` and
    /// `.claude/skills` in the active workspace (project files stay project-scoped).
    pub fn list_for_workspace(data_dir: &Path, workspace: &Path) -> Vec<SkillInfo> {
        let mut result = Self::list(data_dir);
        let mut seen: std::collections::HashSet<String> = result.iter().map(|skill| skill.name.clone()).collect();
        for root in [workspace.join(".agents/skills"), workspace.join(".claude/skills")] {
            for skill in Self::scan(&root) {
                if seen.insert(skill.name.clone()) {
                    result.push(skill);
                }
            }
        }
        result.sort_by(|a, b| a.name.cmp(&b.name));
        result
    }

    fn read_from_root(root: &Path, name: &str, file: Option<&str>) -> Result<String, String> {
        let base = root.join(name).canonicalize().map_err(|_| "скилл не найден".to_string())?;
        if !base.starts_with(root.canonicalize().unwrap_or_else(|_| root.to_path_buf())) {
            return Err("выход за папку скилла запрещён".into());
        }
        let target = base.join(file.unwrap_or("SKILL.md"));
        let canonical = target.canonicalize().map_err(|_| "файл скилла не найден".to_string())?;
        if !canonical.starts_with(&base) { return Err("выход за папку скилла запрещён".into()); }
        std::fs::read_to_string(&canonical).map_err(|e| e.to_string())
    }

    pub fn read(data_dir: &Path, name: &str, file: Option<&str>) -> Result<String, String> {
        Self::read_from_root(&data_dir.join("config/skills"), name, file)
    }

    pub fn read_for_workspace(
        data_dir: &Path,
        workspace: &Path,
        name: &str,
        file: Option<&str>,
    ) -> Result<String, String> {
        if let Ok(text) = Self::read(data_dir, name, file) {
            return Ok(text);
        }
        for root in [workspace.join(".agents/skills"), workspace.join(".claude/skills")] {
            if let Ok(text) = Self::read_from_root(&root, name, file) {
                return Ok(text);
            }
        }
        Err("скилл не найден".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: serde_json::Value,
}

pub struct McpService;

impl McpService {
    pub fn load(data_dir: &Path) -> Result<serde_json::Value, String> {
        let path = data_dir.join("config/mcp.json");
        if !path.exists() { return Ok(serde_json::json!({})); }
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }
}

/// Minimal MCP stdio client: JSON-RPC over newline-delimited stdin/stdout.
/// Each call starts the configured server, performs initialize + one request with a
/// hard timeout, and terminates it. No network home calls of its own.
pub mod mcp_client {
    use super::McpService;
    use serde_json::{json, Value};
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    pub fn servers(data_dir: &std::path::Path) -> Result<Vec<Value>, String> {
        let config = McpService::load(data_dir)?;
        let list = config.get("servers").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(list.into_iter().filter(|server| server.get("enabled").and_then(Value::as_bool).unwrap_or(true)).collect())
    }

    pub fn find<'a>(servers: &'a [Value], name: &str) -> Option<&'a Value> {
        servers.iter().find(|server| server.get("name").and_then(Value::as_str) == Some(name))
    }

    async fn rpc(server: &Value, method: Option<&str>, params: Value) -> Result<Value, String> {
        let command = server.get("command").and_then(Value::as_str).ok_or("у MCP-сервера нет command")?;
        let args: Vec<String> = server.get("args").and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let mut child = Command::new(command)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("MCP {command}: {error}"))?;
        let mut stdin = child.stdin.take().ok_or("MCP stdin недоступен")?;
        let stdout = child.stdout.take().ok_or("MCP stdout недоступен")?;
        let mut lines = BufReader::new(stdout).lines();

        let result = tokio::time::timeout(Duration::from_secs(25), async {
            async fn send(stdin: &mut tokio::process::ChildStdin, value: Value) -> Result<(), String> {
                let mut text = serde_json::to_string(&value).map_err(|e| e.to_string())?;
                text.push('\n');
                stdin.write_all(text.as_bytes()).await.map_err(|e| e.to_string())?;
                stdin.flush().await.map_err(|e| e.to_string())
            }
            async fn read_response(
                lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
                id: i64,
            ) -> Result<Value, String> {
                while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                    if value.get("id").and_then(Value::as_i64) == Some(id) {
                        if let Some(error) = value.get("error") {
                            return Err(format!("MCP error: {error}"));
                        }
                        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                Err("MCP-сервер закрыл stdout без ответа".into())
            }

            send(&mut stdin, json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "HARNESS-S", "version": "2.10.1"}
                }
            })).await?;
            let _ = read_response(&mut lines, 1).await?;
            send(&mut stdin, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
            let Some(method) = method else { return Ok(Value::Null) };
            send(&mut stdin, json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params})).await?;
            read_response(&mut lines, 2).await
        }).await;
        let _ = child.kill().await;
        match result {
            Ok(value) => value,
            Err(_) => Err("MCP-сервер не ответил за 25 с".into()),
        }
    }

    pub async fn list_tools(server: &Value) -> Result<Vec<Value>, String> {
        let result = rpc(server, Some("tools/list"), json!({})).await?;
        Ok(result.get("tools").and_then(Value::as_array).cloned().unwrap_or_default())
    }

    pub async fn call_tool(server: &Value, tool: &str, arguments: Value) -> Result<String, String> {
        let result = rpc(server, Some("tools/call"), json!({"name": tool, "arguments": arguments})).await?;
        if let Some(content) = result.get("content").and_then(Value::as_array) {
            let text = content.iter().filter_map(|item| item.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
            if !text.is_empty() { return Ok(text); }
        }
        Ok(result.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceBookmarks {
    pub current: Option<String>,
}

/// Shared HTTP client setup for tool fetches and provider model discovery.
pub fn http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
        .map_err(|error| error.to_string())
}

pub fn workspace_dir(data_dir: &Path) -> PathBuf {
    let config = data_dir.join("config/workspaces.json");
    if let Ok(text) = std::fs::read_to_string(&config)
        && let Ok(parsed) = serde_json::from_str::<WorkspaceBookmarks>(&text)
            && let Some(current) = parsed.current {
                let expanded = if let Some(rest) = current.strip_prefix("~/") {
                    std::env::var("HOME").map(|home| PathBuf::from(home).join(rest)).unwrap_or_else(|_| PathBuf::from(&current))
                } else { PathBuf::from(current) };
                return expanded;
            }
    data_dir.join("workspace")
}
