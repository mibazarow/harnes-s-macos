//! CDP session for an already-running Chromium, with a clear fallback contract.
//! Uses plain HTTP `/json/list` and a minimal RFC6455 client over localhost TCP.

use base64::Engine as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const CDP_PORT: u16 = 9222;
const CDP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct CdpTarget {
    pub id: String,
    pub title: String,
    pub url: String,
    pub websocket: String,
}

pub fn launch_arguments(profile: &Path, port: u16) -> Vec<String> {
    vec![
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--restore-last-session".into(),
        "--disable-backgrounding-occluded-windows".into(),
    ]
}

pub fn browser_executable(data_dir: &Path) -> Option<PathBuf> {
    for key in ["HARNESS_BROWSER_BIN", "HARNESS_CHROME_BIN"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_file() {
                return Some(path);
            }
        }
    }
    // Linux: look for a system Chromium/Chrome engine first. Tests set
    // HARNESS_BROWSER_DISABLE_SYSTEM=1 to exercise the "no engine" contract.
    if std::env::var("HARNESS_BROWSER_DISABLE_SYSTEM").ok().as_deref() == Some("1") {
        return None;
    }
    const NAMES: [&str; 5] = [
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "chrome",
    ];
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for name in NAMES {
                candidates.push(dir.join(name));
            }
        }
    }
    for name in NAMES {
        candidates.push(PathBuf::from("/usr/bin").join(name));
        candidates.push(PathBuf::from("/usr/local/bin").join(name));
    }
    candidates.push(PathBuf::from("/snap/bin/chromium"));
    for path in candidates {
        if path.is_file() {
            return Some(path);
        }
    }
    let bundle = data_dir.join("HarnessBrowser.app/Contents/MacOS/Google Chrome for Testing");
    if bundle.is_file() {
        return Some(bundle);
    }
    None
}

/// Human-readable list of engine paths checked by `browser_executable`.
pub fn checked_browser_engines(data_dir: &Path) -> String {
    format!(
        "PATH (google-chrome-stable, google-chrome, chromium, chromium-browser, chrome), /usr/bin, /usr/local/bin, /snap/bin/chromium, {}",
        data_dir.join("HarnessBrowser.app/Contents/MacOS/Google Chrome for Testing").display()
    )
}

fn endpoint() -> String {
    std::env::var("HARNESS_CDP_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("http://127.0.0.1:{CDP_PORT}"))
}

fn cdp_hint(endpoint: &str, data_dir: &Path) -> String {
    let profile = data_dir.join("browser-profile");
    format!(
        "CDP недоступен на {endpoint}. Запусти Chromium с флагами --remote-debugging-port=9222 --user-data-dir={} (профиль можно переиспользовать), затем повтори действие.",
        profile.display()
    )
}

async fn list_targets(endpoint: &str) -> Result<Vec<CdpTarget>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(format!("{}/json/list", endpoint.trim_end_matches('/')))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("CDP /json/list HTTP {}", response.status()));
    }
    let value: Value = response.json().await.map_err(|error| error.to_string())?;
    let mut targets = Vec::new();
    for item in value.as_array().cloned().unwrap_or_default() {
        if item.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let Some(websocket) = item.get("webSocketDebuggerUrl").and_then(Value::as_str) else { continue };
        if websocket.is_empty() {
            continue;
        }
        targets.push(CdpTarget {
            id: item.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            title: item.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
            url: item.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
            websocket: websocket.to_string(),
        });
    }
    Ok(targets)
}

async fn create_target(endpoint: &str) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .put(format!("{}/json/new?about:blank", endpoint.trim_end_matches('/')))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("CDP /json/new HTTP {}", response.status()));
    }
    Ok(())
}

struct LaunchedBrowser {
    child: std::process::Child,
}

fn launch_browser(data_dir: &Path) -> Result<LaunchedBrowser, String> {
    let executable = browser_executable(data_dir).ok_or_else(|| {
        format!(
            "браузер (Chromium/Chrome) не найден. Проверены: {}. Укажи путь явно через HARNESS_BROWSER_BIN или HARNESS_CHROME_BIN.",
            checked_browser_engines(data_dir)
        )
    })?;
    let profile = data_dir.join("browser-profile");
    std::fs::create_dir_all(&profile).map_err(|error| error.to_string())?;
    let logs = data_dir.join("logs");
    std::fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
    let log_path = logs.join("browser.log");
    let stdout = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).map_err(|error| error.to_string())?;
    let stderr = stdout.try_clone().map_err(|error| error.to_string())?;
    let child = std::process::Command::new(executable)
        .args(launch_arguments(&profile, CDP_PORT))
        .current_dir(data_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr))
        .spawn()
        .map_err(|error| format!("не удалось запустить браузер: {error}"))?;
    Ok(LaunchedBrowser { child })
}

async fn targets_with_launch(data_dir: &Path) -> Result<Vec<CdpTarget>, String> {
    let endpoint = endpoint();
    if let Ok(targets) = list_targets(&endpoint).await {
        return Ok(targets);
    }
    if browser_executable(data_dir).is_none() {
        return Err(cdp_hint(&endpoint, data_dir));
    }
    let mut browser = launch_browser(data_dir)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Ok(targets) = list_targets(&endpoint).await
            && !targets.is_empty()
        {
            return Ok(targets);
        }
        if matches!(browser.child.try_wait(), Ok(Some(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "Браузер не открыл CDP-порт {CDP_PORT} за 6 с. {}",
        cdp_hint(&endpoint, data_dir)
    ))
}

struct CdpClient {
    stream: TcpStream,
    buffer: Vec<u8>,
    next_id: u64,
    mask_counter: u32,
}

impl CdpClient {
    async fn connect(ws_url: &str) -> Result<Self, String> {
        let rest = ws_url.strip_prefix("ws://").ok_or_else(|| format!("поддерживается только ws://: {ws_url}"))?;
        let (host_port, path) = rest.split_once('/').map(|(host, path)| (host, format!("/{path}"))).unwrap_or((rest, "/".into()));
        let stream = tokio::time::timeout(CDP_TIMEOUT, TcpStream::connect(host_port))
            .await
            .map_err(|_| format!("CDP connect timeout: {host_port}"))?
            .map_err(|error| format!("CDP connect {host_port}: {error}"))?;
        let mut client = Self { stream, buffer: Vec::new(), next_id: 0, mask_counter: 1 };
        let key_bytes = {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            now.to_le_bytes().to_vec()
        };
        let key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        tokio::time::timeout(CDP_TIMEOUT, client.stream.write_all(request.as_bytes()))
            .await
            .map_err(|_| "CDP handshake timeout".to_string())?
            .map_err(|error| error.to_string())?;
        let mut header = Vec::new();
        let deadline = Instant::now() + CDP_TIMEOUT;
        loop {
            if let Some(pos) = header.windows(4).position(|window| window == b"\r\n\r\n") {
                let leftover = header[pos + 4..].to_vec();
                header.truncate(pos + 4);
                client.buffer.extend_from_slice(&leftover);
                break;
            }
            if Instant::now() >= deadline {
                return Err("CDP handshake timeout".into());
            }
            let mut temp = [0u8; 1024];
            let read = tokio::time::timeout(Duration::from_millis(500), client.stream.read(&mut temp))
                .await
                .map_err(|_| "CDP handshake timeout".to_string())?
                .map_err(|error| error.to_string())?;
            if read == 0 {
                return Err("CDP закрыл соединение на handshake".into());
            }
            header.extend_from_slice(&temp[..read]);
        }
        let head = String::from_utf8_lossy(&header);
        if !head.starts_with("HTTP/1.1 101") {
            return Err(format!("CDP handshake отклонён: {}", head.lines().next().unwrap_or("")));
        }
        Ok(client)
    }

    async fn read_exact_n(&mut self, count: usize) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.buffer.len() < count {
            if Instant::now() >= deadline {
                return Err("CDP read timeout".into());
            }
            let mut temp = [0u8; 4096];
            let read = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut temp))
                .await
                .map_err(|_| "CDP read timeout".to_string())?
                .map_err(|error| error.to_string())?;
            if read == 0 {
                return Err("CDP закрыл соединение".into());
            }
            self.buffer.extend_from_slice(&temp[..read]);
        }
        let result = self.buffer[..count].to_vec();
        self.buffer.drain(..count);
        Ok(result)
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let length = payload.len();
        if length < 126 {
            frame.push(0x80 | length as u8);
        } else if length <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
        self.mask_counter = self.mask_counter.wrapping_add(0x9e3779b9);
        let mask = self.mask_counter.to_le_bytes();
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        tokio::time::timeout(CDP_TIMEOUT, self.stream.write_all(&frame))
            .await
            .map_err(|_| "CDP write timeout".to_string())?
            .map_err(|error| error.to_string())
    }

    async fn read_message(&mut self) -> Result<Value, String> {
        let mut message = Vec::new();
        loop {
            let head = self.read_exact_n(2).await?;
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let mut length = (head[1] & 0x7f) as usize;
            if length == 126 {
                let bytes = self.read_exact_n(2).await?;
                length = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
            } else if length == 127 {
                let bytes = self.read_exact_n(8).await?;
                length = u64::from_be_bytes(bytes.try_into().unwrap_or([0; 8])) as usize;
            }
            let mask = if masked { Some(self.read_exact_n(4).await?) } else { None };
            let mut payload = self.read_exact_n(length).await?;
            if let Some(mask) = mask {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index % 4];
                }
            }
            match opcode {
                0x1 | 0x0 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        break;
                    }
                }
                0x8 => return Err("CDP закрыл websocket".into()),
                0x9 => {
                    self.send_frame(0xA, &payload).await?;
                }
                _ => {}
            }
        }
        serde_json::from_slice(&message).map_err(|error| format!("CDP JSON: {error}"))
    }

    async fn read_message_timeout(&mut self, timeout: Duration) -> Result<Option<Value>, String> {
        match tokio::time::timeout(timeout, self.read_message()).await {
            Ok(Ok(value)) => Ok(Some(value)),
            Ok(Err(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let payload = serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))
            .map_err(|error| error.to_string())?;
        self.send_frame(0x1, &payload).await?;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if Instant::now() >= deadline {
                return Err(format!("CDP {method}: таймаут"));
            }
            let message = self.read_message_timeout(Duration::from_secs(10)).await?
                .ok_or_else(|| format!("CDP {method}: таймаут"))?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(format!("CDP {method}: {error}"));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.next_id += 1;
        let payload = serde_json::to_vec(&json!({"id": self.next_id, "method": method, "params": params}))
            .map_err(|error| error.to_string())?;
        self.send_frame(0x1, &payload).await
    }
}

async fn eval_value(client: &mut CdpClient, expression: &str) -> Result<Value, String> {
    let result = client.call("Runtime.evaluate", json!({
        "expression": expression,
        "returnByValue": true,
        "awaitPromise": true
    })).await?;
    if let Some(exception) = result.get("exceptionDetails") {
        return Err(format!("JS: {}", exception.get("text").and_then(Value::as_str).unwrap_or("ошибка")));
    }
    Ok(result.get("result").and_then(|value| value.get("value")).cloned().unwrap_or(Value::Null))
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
    }
}

async fn wait_ready(client: &mut CdpClient, timeout_ms: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let state = value_text(&eval_value(client, "document.readyState").await?);
        if state == "complete" || state == "interactive" {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn choose_target(targets: &[CdpTarget], active: Option<usize>) -> usize {
    active.filter(|index| *index < targets.len()).unwrap_or_else(|| targets.len().saturating_sub(1))
}

fn js_selector(selector: &str) -> String {
    serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into())
}

async fn action_goto(
    client: &mut CdpClient,
    args: &Value,
    action: &str,
) -> Result<String, String> {
    let url = args.get("url").and_then(Value::as_str).ok_or("url обязателен")?;
    let _ = client.call("Page.enable", json!({})).await;
    client.call("Page.navigate", json!({"url": url})).await?;
    wait_ready(client, args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(20_000)).await?;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let title = value_text(&eval_value(client, "document.title").await?);
    let current_url = value_text(&eval_value(client, "location.href").await?);
    let mut out = format!("title: {title}\nurl: {current_url}");
    if action == "open" {
        let text = value_text(&eval_value(client, "document.body ? document.body.innerText : ''").await?);
        out.push('\n');
        out.push_str(&text.chars().take(20_000).collect::<String>());
    }
    Ok(out)
}

async fn action_page(client: &mut CdpClient, action: &str, args: &Value, data_dir: &Path) -> Result<String, String> {
    match action {
        "goto" | "open" => action_goto(client, args, action).await,
        "text" => {
            let text = value_text(&eval_value(client, "document.body ? document.body.innerText : ''").await?);
            Ok(text.chars().take(20_000).collect())
        }
        "html" => {
            let html = value_text(&eval_value(client, "document.documentElement ? document.documentElement.outerHTML : ''").await?);
            Ok(html.chars().take(20_000).collect())
        }
        "click" => {
            let selector = args.get("selector").and_then(Value::as_str).ok_or("selector обязателен")?;
            let expr = format!(
                "(() => {{ const el = document.querySelector({}); if (!el) return false; el.click(); return true; }})()",
                js_selector(selector)
            );
            if eval_value(client, &expr).await? != Value::Bool(true) {
                return Err(format!("selector не найден: {selector}"));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(format!("clicked {selector}"))
        }
        "fill" => {
            let selector = args.get("selector").and_then(Value::as_str).ok_or("selector обязателен")?;
            let value = args.get("value").and_then(Value::as_str).unwrap_or("");
            let expr = format!(
                "(() => {{ const el = document.querySelector({}); if (!el) return false; el.focus(); el.value = {}; el.dispatchEvent(new Event('input', {{bubbles: true}})); el.dispatchEvent(new Event('change', {{bubbles: true}})); return true; }})()",
                js_selector(selector),
                serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
            );
            if eval_value(client, &expr).await? != Value::Bool(true) {
                return Err(format!("selector не найден: {selector}"));
            }
            Ok(format!("filled {selector}"))
        }
        "eval" => {
            let expression = args.get("expression").and_then(Value::as_str).ok_or("expression обязателен")?;
            let value = eval_value(client, expression).await?;
            Ok(value_text(&value).chars().take(20_000).collect())
        }
        "wait" => {
            let timeout = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(20_000);
            if let Some(selector) = args.get("selector").and_then(Value::as_str) {
                let expr = format!("Boolean(document.querySelector({}))", js_selector(selector));
                let deadline = Instant::now() + Duration::from_millis(timeout);
                loop {
                    if eval_value(client, &expr).await? == Value::Bool(true) {
                        return Ok(format!("visible: {selector}"));
                    }
                    if Instant::now() >= deadline {
                        return Err(format!("selector не появился за {timeout} мс: {selector}"));
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            let ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(500).min(10_000);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(format!("подождал {ms} мс"))
        }
        "back" | "forward" => {
            let history = client.call("Page.getNavigationHistory", json!({})).await?;
            let current = history.get("currentIndex").and_then(Value::as_i64).unwrap_or(0);
            let entries = history.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
            let target = if action == "back" { current - 1 } else { current + 1 };
            if target < 0 || target as usize >= entries.len() {
                return Ok("история закончилась".into());
            }
            let entry_id = entries[target as usize].get("id").cloned().unwrap_or(Value::Null);
            client.call("Page.navigateToHistoryEntry", json!({"entryId": entry_id})).await?;
            wait_ready(client, 20_000).await?;
            Ok(value_text(&eval_value(client, "location.href").await?))
        }
        "reload" => {
            let _ = client.call("Page.enable", json!({})).await;
            let _ = client.call("Page.reload", json!({})).await;
            wait_ready(client, 20_000).await?;
            Ok(format!("url: {}", value_text(&eval_value(client, "location.href").await?)))
        }
        "screenshot" => {
            let result = client.call("Page.captureScreenshot", json!({"format": "png"})).await?;
            let encoded = result.get("data").and_then(Value::as_str).ok_or("CDP не вернул PNG")?;
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|error| error.to_string())?;
            let path = args.get("path").and_then(Value::as_str).map(PathBuf::from)
                .map(|path| if path.is_absolute() { path } else { data_dir.join(path) })
                .unwrap_or_else(|| data_dir.join("artifacts").join(format!("page-{}.png", crate::storage::now_epoch_seconds())));
            if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
            Ok(format!("Скриншот: {}", path.display()))
        }
        "network" => {
            let _ = client.call("Network.enable", json!({})).await;
            if args.get("reload").and_then(Value::as_bool) == Some(true) {
                let _ = client.notify("Page.reload", json!({})).await;
            }
            let wait_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(2_000).min(30_000);
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            let mut entries: std::collections::HashMap<String, (Option<i64>, String, String, Option<String>)> = std::collections::HashMap::new();
            while Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let wait = remaining.min(Duration::from_millis(200));
                let Some(message) = client.read_message_timeout(wait).await? else { continue };
                let method = message.get("method").and_then(Value::as_str).unwrap_or("");
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                if method == "Network.requestWillBeSent" {
                    let request_id = params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                    let request = params.get("request").cloned().unwrap_or(Value::Null);
                    let url = request.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                    let request_method = request.get("method").and_then(Value::as_str).unwrap_or("GET").to_string();
                    let kind = request.get("type").and_then(Value::as_str).map(str::to_string);
                    entries.insert(request_id, (None, request_method, url, kind));
                } else if method == "Network.responseReceived" {
                    let request_id = params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                    if let Some(entry) = entries.get_mut(&request_id) {
                        let response = params.get("response").cloned().unwrap_or(Value::Null);
                        entry.0 = response.get("status").and_then(Value::as_i64);
                        if let Some(mime) = response.get("mimeType").and_then(Value::as_str) {
                            entry.3 = Some(mime.to_string());
                        }
                    }
                }
            }
            let mut list: Vec<_> = entries.into_values().collect();
            list.sort_by(|a, b| a.2.cmp(&b.2));
            let mut out = vec![format!("requests: {}{}", list.len(), if args.get("reload").and_then(Value::as_bool) == Some(true) { " (после reload)" } else { "" })];
            for (status, method, url, kind) in list.into_iter().take(200) {
                let status = status.map(|value| value.to_string()).unwrap_or_else(|| "-".into());
                out.push(format!("{status} {method} {url}{}", kind.map(|value| format!(" {value}")).unwrap_or_default()));
            }
            Ok(out.join("\n"))
        }
        "state" => {
            let path = args.get("path").and_then(Value::as_str).map(PathBuf::from).ok_or("path обязателен")?;
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("save");
            if mode == "load" {
                let raw = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
                let value: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
                if let Some(cookies) = value.get("cookies").and_then(Value::as_array) {
                    let _ = client.call("Network.setCookies", json!({"cookies": cookies})).await;
                }
                if let Some(url) = value.get("url").and_then(Value::as_str) {
                    let _ = client.call("Page.enable", json!({})).await;
                    let _ = client.call("Page.navigate", json!({"url": url})).await;
                    wait_ready(client, 20_000).await?;
                }
                if let Some(storage) = value.pointer("/storage/localStorage").and_then(Value::as_object) {
                    for (key, entry) in storage {
                        let _ = eval_value(client, &format!(
                            "localStorage.setItem({}, {})",
                            serde_json::to_string(key).unwrap_or_default(),
                            serde_json::to_string(entry.as_str().unwrap_or("")).unwrap_or_default()
                        )).await;
                    }
                }
                return Ok(format!("state loaded: {} cookies={}", path.display(), value.get("cookies").and_then(Value::as_array).map(Vec::len).unwrap_or(0)));
            }
            let cookies = client.call("Network.getAllCookies", json!({})).await
                .ok().and_then(|value| value.get("cookies").cloned()).unwrap_or_else(|| json!([]));
            let storage = eval_value(client, "({ localStorage: Object.fromEntries(Object.entries(localStorage)), sessionStorage: Object.fromEntries(Object.entries(sessionStorage)) })").await
                .unwrap_or_else(|_| json!({}));
            let url = value_text(&eval_value(client, "location.href").await?);
            let payload = json!({"url": url, "cookies": cookies, "storage": storage});
            if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::write(&path, serde_json::to_string_pretty(&payload).unwrap_or_default()).map_err(|error| error.to_string())?;
            Ok(format!("state saved: {} cookies={}", path.display(), payload.get("cookies").and_then(Value::as_array).map(Vec::len).unwrap_or(0)))
        }
        other => Err(format!("browser CDP: неизвестное действие {other}")),
    }
}

/// Returns `Ok(Some(output))` when CDP handled the action, `Ok(None)` when the caller
/// should use the HTTP fallback, or a clear error forbidding CDP-only actions.
pub async fn try_execute(
    args: &Value,
    active: &mut Option<usize>,
    data_dir: &Path,
) -> Result<Option<String>, String> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let endpoint = endpoint();
    let targets = match targets_with_launch(data_dir).await {
        Ok(targets) => targets,
        Err(error) => {
            let fallback = ["goto", "open", "text", "html", "list", "tabs", "switch", "back", "forward", "reload", "click", "wait", "state"];
            if fallback.contains(&action.as_str()) {
                return Ok(None);
            }
            return Err(error);
        }
    };
    if action == "list" || action == "tabs" {
        let index = choose_target(&targets, *active);
        *active = Some(index);
        let mut out = vec![format!(
            "session: port={} tabs={} current={index}",
            endpoint.rsplit(':').next().unwrap_or("9222"),
            targets.len()
        )];
        for (position, target) in targets.iter().enumerate() {
            out.push(format!(
                "{position} {} {} {}",
                if position == index { "*" } else { " " },
                target.url,
                target.title
            ));
        }
        return Ok(Some(out.join("\n")));
    }
    if action == "switch" {
        let index = args.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        if index >= targets.len() {
            return Err(format!("index вне диапазона: вкладок {}", targets.len()));
        }
        *active = Some(index);
        let target = &targets[index];
        return Ok(Some(format!("title: {}\nurl: {}", target.title, target.url)));
    }
    if targets.is_empty() && (action == "goto" || action == "open") {
        create_target(&endpoint).await?;
    }
    let mut targets = if targets.is_empty() && (action == "goto" || action == "open") {
        list_targets(&endpoint).await?
    } else {
        targets
    };
    if targets.is_empty() {
        let fallback = ["goto", "open", "text", "html", "list", "tabs", "switch", "back", "forward", "reload", "click", "wait", "state"];
        if fallback.contains(&action.as_str()) {
            return Ok(None);
        }
        return Err(cdp_hint(&endpoint, data_dir));
    }
    let index = choose_target(&targets, *active);
    *active = Some(index);
    let target = targets.swap_remove(index);
    let mut client = CdpClient::connect(&target.websocket).await?;
    let _ = client.call("Page.enable", json!({})).await;
    let output = action_page(&mut client, &action, args, data_dir).await?;
    Ok(Some(output))
}
