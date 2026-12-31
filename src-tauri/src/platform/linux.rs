//! Linux (Cinnamon / Wayland, with X11 fallbacks) implementation of `PlatformOps`.
//!
//! Everything here calls local system utilities (`gdbus`, `busctl`, `wl-copy`,
//! `ydotool`, `plocate`, `nmcli`, ...) and the small AT-SPI Python helper embedded
//! below. No new network calls are introduced and no contents of the clipboard or
//! secrets are ever logged.

use super::{PlatformError, PlatformOps, PlatformResult};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static SCREENSHOT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CAFFEINATE_PID: OnceLock<Mutex<Option<u32>>> = OnceLock::new();

const DEFAULT_TIMEOUT_MS: u64 = 3_000;

pub struct LinuxPlatformOps;

pub static LINUX: LinuxPlatformOps = LinuxPlatformOps;

fn data_dir() -> PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(crate::storage::data_dir)
}

fn err(message: impl Into<String>) -> PlatformError {
    PlatformError(message.into())
}

fn fail<T>(message: impl Into<String>) -> PlatformResult<T> {
    Err(err(message))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(&format!("\n…[обрезано: показано {max} символов]"));
    out
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn which(tool: &str) -> Option<PathBuf> {
    if tool.contains('/') {
        let path = PathBuf::from(tool);
        return if is_executable(&path) { Some(path) } else { None };
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(tool);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn require_tool(tool: &str, install_hint: &str) -> PlatformResult<PathBuf> {
    which(tool).ok_or_else(|| err(format!("{tool} не установлен: {install_hint}")))
}

struct RunOutcome {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl RunOutcome {
    /// Best human-readable error text: stderr when present, stdout otherwise.
    fn detail(&self) -> &str {
        if self.stderr.is_empty() { &self.stdout } else { &self.stderr }
    }
}

fn run_command_env(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout_ms: u64,
) -> PlatformResult<RunOutcome> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.raw_os_error() == Some(26) => {
            // ETXTBSY: a just-written test fixture script may still be held by a
            // concurrent fork; retry once after a short pause.
            std::thread::sleep(Duration::from_millis(60));
            let mut retry = Command::new(program);
            retry
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (key, value) in envs {
                retry.env(key, value);
            }
            retry
                .spawn()
                .map_err(|error| err(format!("не удалось запустить {program}: {error}")))?
        }
        Err(error) => return Err(err(format!("не удалось запустить {program}: {error}"))),
    };
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let mut stderr = child.stderr.take().expect("stderr pipe");
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed().as_millis() as u64 >= timeout_ms {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(err(format!("{program} не успел за {timeout_ms} мс")));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(err(format!("{program}: {error}"))),
        }
    };
    let out = out_thread.join().unwrap_or_default();
    let errout = err_thread.join().unwrap_or_default();
    Ok(RunOutcome {
        ok: status.success(),
        code: status.code(),
        stdout: String::from_utf8_lossy(&out).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&errout).trim_end().to_string(),
    })
}

fn run_command(program: &str, args: &[&str], timeout_ms: u64) -> PlatformResult<RunOutcome> {
    run_command_env(program, args, &[], timeout_ms)
}

fn run_ok(program: &str, args: &[&str], timeout_ms: u64) -> PlatformResult<String> {
    let out = run_command(program, args, timeout_ms)?;
    if out.ok {
        Ok(out.stdout)
    } else {
        let detail = if out.stderr.trim().is_empty() {
            out.stdout.trim().to_string()
        } else {
            out.stderr.trim().to_string()
        };
        Err(err(format!(
            "{program} завершился с ошибкой{}: {}",
            out.code.map(|c| format!(" (код {c})")).unwrap_or_default(),
            truncate_chars(&detail, 800)
        )))
    }
}

fn run_with_input(
    program: &str,
    args: &[&str],
    input: &[u8],
    timeout_ms: u64,
) -> PlatformResult<RunOutcome> {
    // wl-copy/xclip fork a background owner of the selection that inherits open
    // pipes; keep stdout/stderr on /dev/null so we never block reading them.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| err(format!("не удалось запустить {program}: {error}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
        // stdin is closed here so wl-copy/xclip see EOF
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed().as_millis() as u64 >= timeout_ms {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(err(format!("{program} не успел за {timeout_ms} мс")));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(err(format!("{program}: {error}"))),
        }
    };
    Ok(RunOutcome {
        ok: status.success(),
        code: status.code(),
        stdout: String::new(),
        stderr: String::new(),
    })
}

fn spawn_detached(program: &str, args: &[&str]) -> PlatformResult<u32> {
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| err(format!("не удалось запустить {program}: {error}")))?;
    Ok(child.id())
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn arg_f64(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })
}

fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|value| {
        value.as_u64().or_else(|| {
            value
                .as_str()
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
    })
}

fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|value| {
        value.as_i64().or_else(|| {
            value
                .as_str()
                .and_then(|s| s.trim().parse::<i64>().ok())
        })
    })
}

fn need_confirm(args: &Value, action: &str) -> PlatformResult<()> {
    if args
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Ok(())
    } else {
        fail(format!("{action}: требуется confirm: true"))
    }
}

fn session_is_wayland() -> bool {
    std::env::var("WAYLAND_DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

fn session_display() -> Option<String> {
    std::env::var("DISPLAY").ok().filter(|v| !v.trim().is_empty())
}

fn typed_data(value: &Value) -> &Value {
    value.get("data").unwrap_or(value)
}

fn prop_bool(props: &Value, key: &str) -> Option<bool> {
    props.get(key).map(typed_data).and_then(Value::as_bool)
}

fn prop_string(props: &Value, key: &str) -> Option<String> {
    props
        .get(key)
        .map(typed_data)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn read_trim(path: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn os_pretty_name() -> String {
    if let Ok(text) = fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
                return rest.trim_matches('"').to_string();
            }
        }
    }
    "Linux".into()
}

fn kernel_version() -> String {
    read_trim("/proc/sys/kernel/osrelease").unwrap_or_else(|| "неизвестно".into())
}

fn uptime_seconds() -> Option<f64> {
    read_trim("/proc/uptime")
        .and_then(|line| line.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
}

fn format_uptime(seconds: f64) -> String {
    let total = seconds.round() as u64;
    let days = total / 86400;
    let hours = (total % 86400) / 3600;
    let minutes = (total % 3600) / 60;
    if days > 0 {
        format!("{days} д {hours} ч {minutes} мин")
    } else if hours > 0 {
        format!("{hours} ч {minutes} мин")
    } else {
        format!("{minutes} мин")
    }
}

fn plocate_database() -> Option<PathBuf> {
    for candidate in ["/var/lib/plocate/plocate.db", "/var/lib/mlocate/mlocate.db"] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn plocate_home_excluded() -> bool {
    let Ok(text) = fs::read_to_string("/etc/updatedb.conf") else {
        return false;
    };
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("PRUNEPATHS=") {
            if rest.contains("/home") && !rest.contains("/home/.ecryptfs") {
                return true;
            }
            if rest.split_whitespace().any(|path| path.trim_matches('"') == "/home") {
                return true;
            }
        }
    }
    false
}

fn clash_listening() -> bool {
    let Ok(out) = run_command("ss", &["-ltnH"], 1_500) else {
        return false;
    };
    if !out.ok {
        return false;
    }
    out.stdout
        .lines()
        .any(|line| line.split_whitespace().any(|field| field.ends_with(":7897")))
}

fn systemd_user_active(unit: &str) -> bool {
    run_command("systemctl", &["--user", "is-active", unit], 1_500)
        .map(|out| out.stdout.trim() == "active")
        .unwrap_or(false)
}

fn permissions_summary() -> String {
    let mut lines = Vec::new();
    lines.push(format!("ОС: {} (ядро {})", os_pretty_name(), kernel_version()));
    let session = if session_is_wayland() {
        let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        let display = session_display().unwrap_or_else(|| ":0".into());
        format!("Wayland ({wayland}, Xwayland {display})")
    } else {
        format!("X11 (DISPLAY {})", session_display().unwrap_or_else(|| ":0".into()))
    };
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "неизвестно".into());
    lines.push(format!(
        "Сессия: {session}; композитор: {}",
        if desktop.to_lowercase().contains("cinnamon") {
            "Cinnamon/Muffin".to_string()
        } else {
            desktop
        }
    ));

    let available: &[&str] = &[
        "notify-send",
        "wl-copy",
        "wl-paste",
        "xclip",
        "ydotool",
        "ydotoold",
        "cinnamon-screenshot",
        "xrandr",
        "brightnessctl",
        "nmcli",
        "ss",
        "resolvectl",
        "ping",
        "plocate",
        "gio",
        "xdg-open",
        "gtk-launch",
        "wmctrl",
        "systemctl",
        "loginctl",
        "upower",
        "systemd-inhibit",
        "powerprofilesctl",
        "cinnamon-screensaver-command",
        "pactl",
        "wpctl",
        "sensors",
        "avahi-browse",
        "lsblk",
        "udisksctl",
        "curl",
        "gsettings",
        "busctl",
        "gdbus",
    ];
    let found: Vec<&str> = available.iter().copied().filter(|tool| which(tool).is_some()).collect();
    lines.push(format!("Доступно: {}", found.join(", ")));

    let mut missing = Vec::new();
    if which("tesseract").is_none() {
        missing.push("OCR (нет tesseract — sudo apt install tesseract-ocr tesseract-ocr-rus)");
    }
    if which("playerctl").is_none() {
        missing.push("медиаплеер (нет playerctl)");
    }
    if which("ddcutil").is_none() {
        missing.push("яркость внешних мониторов (нет ddcutil)");
    }
    if which("wtype").is_none() {
        missing.push("wtype (используется ydotool)");
    }
    if which("wl-copy").is_none() && which("xclip").is_none() {
        missing.push("буфер обмена (sudo apt install wl-clipboard xclip)");
    }
    if which("ydotool").is_none() {
        missing.push("ydotool (sudo apt install ydotool)");
    }
    if which("nmcli").is_none() {
        missing.push("Wi-Fi (sudo apt install network-manager)");
    }
    if which("brightnessctl").is_none() {
        missing.push("яркость экрана (sudo apt install brightnessctl)");
    }
    if which("plocate").is_none() && which("locate").is_none() {
        missing.push("поиск файлов (sudo apt install plocate)");
    }
    if session_is_wayland() {
        missing.push("список/активация окон (Cinnamon Wayland не публикует окна, нет foreign-toplevel)");
        missing.push("expect_frontmost без AT-SPI (активное окно недоступно напрямую)");
        missing.push("Mission Control / Stage Manager (аналогов нет)");
    }
    missing.push("чтение центра уведомлений (D-Bus API истории нет)");
    missing.push("AppleScript/JXA и Time Machine (на Linux их нет)");
    lines.push(format!("Недоступно: {}", missing.join("; ")));

    let uinput_ok = fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok();
    let ydotoold_active = systemd_user_active("ydotoold")
        || PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/0".into()))
            .join(".ydotool_socket")
            .exists();
    let atspi_active = systemd_user_active("at-spi-dbus-bus");
    let pyatspi_ok = Path::new("/usr/lib/python3/dist-packages/pyatspi/__init__.py").is_file()
        || Path::new("/usr/lib/python3/dist-packages/pyatspi/__init__.so").is_file();
    lines.push(format!(
        "Права/службы: /dev/uinput {}; ydotoold {}; AT-SPI {} (pyatspi {})",
        if uinput_ok { "доступен" } else { "недоступен (проверь группу input)" },
        if ydotoold_active { "работает" } else { "не активен (systemctl --user enable --now ydotoold)" },
        if atspi_active { "active" } else { "не активен" },
        if pyatspi_ok { "есть" } else { "нет" },
    ));

    match plocate_database() {
        Some(db) => {
            let meta = fs::metadata(&db).ok();
            let size_mb = meta.as_ref().map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
            let empty_home = plocate_home_excluded();
            lines.push(format!(
                "Индекс файлов: plocate ({:.1} МБ){}",
                size_mb,
                if empty_home {
                    "; /home исключён в /etc/updatedb.conf — поиск по home не покрыт"
                } else {
                    "; домашний каталог индексируется"
                }
            ));
        }
        None => lines.push("Индекс файлов: plocate.db не найден (sudo updatedb / cron.daily/plocate)".into()),
    }

    let proxy_mode = run_ok("gsettings", &["get", "org.gnome.system.proxy", "mode"], 1500)
        .unwrap_or_else(|_| "'unknown'".into());
    lines.push(format!(
        "Прокси: системный режим {}; Clash/verge-mihomo на 7897 {}",
        proxy_mode.trim_matches('\''),
        if clash_listening() { "слушает" } else { "не слушает" }
    ));
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// DisplayConfig (org.cinnamon.Muffin.DisplayConfig)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DisplayMode {
    id: String,
    width: i64,
    height: i64,
    refresh: f64,
    is_current: bool,
}

#[derive(Clone, Debug)]
struct DisplayMonitor {
    connector: String,
    vendor: String,
    product: String,
    builtin: bool,
    display_name: String,
    modes: Vec<DisplayMode>,
}

#[derive(Clone, Debug)]
struct MonitorRef {
    connector: String,
    mode_id: String,
}

#[derive(Clone, Debug)]
struct LogicalMonitor {
    x: i64,
    y: i64,
    scale: f64,
    transform: u32,
    primary: bool,
    monitors: Vec<MonitorRef>,
}

struct DisplayState {
    serial: u32,
    monitors: Vec<DisplayMonitor>,
    logicals: Vec<LogicalMonitor>,
}

impl DisplayState {
    fn monitor(&self, connector: &str) -> Option<&DisplayMonitor> {
        self.monitors.iter().find(|m| m.connector == connector)
    }

    fn current_mode(&self, connector: &str) -> Option<&DisplayMode> {
        self.monitor(connector)
            .and_then(|m| m.modes.iter().find(|mode| mode.is_current))
    }

    fn mode_by_id(&self, connector: &str, mode_id: &str) -> Option<&DisplayMode> {
        self.monitor(connector)
            .and_then(|m| m.modes.iter().find(|mode| mode.id == mode_id))
    }
}

fn logical_size(mode: &DisplayMode, scale: f64, transform: u32) -> (i64, i64) {
    let (mut width, mut height) = (mode.width as f64, mode.height as f64);
    if transform % 2 == 1 {
        std::mem::swap(&mut width, &mut height);
    }
    let scale = if scale > 0.0 { scale } else { 1.0 };
    (
        (width / scale).round().max(1.0) as i64,
        (height / scale).round().max(1.0) as i64,
    )
}

fn logical_size_for(state: &DisplayState, lm: &LogicalMonitor) -> (i64, i64) {
    for monitor_ref in &lm.monitors {
        if let Some(mode) = state.mode_by_id(&monitor_ref.connector, &monitor_ref.mode_id) {
            return logical_size(mode, lm.scale, lm.transform);
        }
    }
    (1, 1)
}

#[derive(Clone)]
struct DisplayView {
    index: usize,
    connector: String,
    name: String,
    builtin: bool,
    x: i64,
    y: i64,
    scale: f64,
    transform: u32,
    primary: bool,
    mode: DisplayMode,
    logical_width: i64,
    logical_height: i64,
}

fn display_views(state: &DisplayState) -> Vec<DisplayView> {
    let mut views = Vec::new();
    for lm in &state.logicals {
        let (lw, lh) = logical_size_for(state, lm);
        for monitor_ref in &lm.monitors {
            let Some(monitor) = state.monitor(&monitor_ref.connector) else { continue };
            let Some(mode) = state
                .mode_by_id(&monitor_ref.connector, &monitor_ref.mode_id)
                .or_else(|| state.current_mode(&monitor_ref.connector))
            else {
                continue;
            };
            let name = if monitor.display_name.is_empty() {
                if monitor.product.is_empty() {
                    monitor.connector.clone()
                } else {
                    format!("{} {}", monitor.vendor, monitor.product).trim().to_string()
                }
            } else {
                monitor.display_name.clone()
            };
            views.push(DisplayView {
                index: views.len(),
                connector: monitor.connector.clone(),
                name,
                builtin: monitor.builtin,
                x: lm.x,
                y: lm.y,
                scale: lm.scale,
                transform: lm.transform,
                primary: lm.primary,
                mode: mode.clone(),
                logical_width: lw,
                logical_height: lh,
            });
        }
    }
    views
}

fn logical_bbox(state: &DisplayState) -> (f64, f64, f64, f64) {
    let mut min_x = f64::MAX;
    let mut min_y = f64::MAX;
    let mut max_x = f64::MIN;
    let mut max_y = f64::MIN;
    for lm in &state.logicals {
        let (lw, lh) = logical_size_for(state, lm);
        min_x = min_x.min(lm.x as f64);
        min_y = min_y.min(lm.y as f64);
        max_x = max_x.max(lm.x as f64 + lw as f64);
        max_y = max_y.max(lm.y as f64 + lh as f64);
    }
    if min_x == f64::MAX {
        (0.0, 0.0, 1.0, 1.0)
    } else {
        (min_x, min_y, (max_x - min_x).max(1.0), (max_y - min_y).max(1.0))
    }
}

fn get_display_state() -> PlatformResult<DisplayState> {
    require_tool("busctl", "sudo apt install systemd")?;
    let out = run_command(
        "busctl",
        &[
            "--user",
            "--json=short",
            "call",
            "org.cinnamon.Muffin.DisplayConfig",
            "/org/cinnamon/Muffin/DisplayConfig",
            "org.cinnamon.Muffin.DisplayConfig",
            "GetCurrentState",
        ],
        3_000,
    )?;
    if !out.ok {
        return fail(format!(
            "Cinnamon DisplayConfig недоступен (нужна сессия Cinnamon Wayland): {}",
            truncate_chars(out.detail(), 400)
        ));
    }
    let root: Value = serde_json::from_str(&out.stdout)
        .map_err(|error| err(format!("не разобран ответ DisplayConfig: {error}")))?;
    let data = root
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| err("DisplayConfig.GetCurrentState вернул неожиданный формат"))?;
    if data.len() < 3 {
        return fail("DisplayConfig.GetCurrentState вернул неполные данные");
    }
    let serial = data[0].as_u64().unwrap_or(0) as u32;
    let mut monitors = Vec::new();
    for item in data[1].as_array().cloned().unwrap_or_default() {
        let Some(parts) = item.as_array() else { continue };
        if parts.len() < 3 {
            continue;
        }
        let info = parts[0].as_array().cloned().unwrap_or_default();
        let connector = info.first().and_then(Value::as_str).unwrap_or("").to_string();
        let vendor = info.get(1).and_then(Value::as_str).unwrap_or("").to_string();
        let product = info.get(2).and_then(Value::as_str).unwrap_or("").to_string();
        let mut modes = Vec::new();
        for mode_item in parts[1].as_array().cloned().unwrap_or_default() {
            let Some(mode_parts) = mode_item.as_array() else { continue };
            if mode_parts.len() < 7 {
                continue;
            }
            let props = &mode_parts[6];
            modes.push(DisplayMode {
                id: mode_parts[0].as_str().unwrap_or("").to_string(),
                width: mode_parts[1].as_i64().unwrap_or(0),
                height: mode_parts[2].as_i64().unwrap_or(0),
                refresh: mode_parts[3].as_f64().unwrap_or(0.0),
                is_current: prop_bool(props, "is-current").unwrap_or(false),
            });
        }
        let props = &parts[2];
        monitors.push(DisplayMonitor {
            connector,
            vendor,
            product,
            builtin: prop_bool(props, "is-builtin").unwrap_or(false),
            display_name: prop_string(props, "display-name").unwrap_or_default(),
            modes,
        });
    }
    let mut logicals = Vec::new();
    for item in data[2].as_array().cloned().unwrap_or_default() {
        let Some(parts) = item.as_array() else { continue };
        if parts.len() < 6 {
            continue;
        }
        let mut monitor_refs = Vec::new();
        for monitor in parts[5].as_array().cloned().unwrap_or_default() {
            let Some(tuple) = monitor.as_array() else { continue };
            let connector = tuple.first().and_then(Value::as_str).unwrap_or("").to_string();
            let mode_id = monitors
                .iter()
                .find(|m: &&DisplayMonitor| m.connector == connector)
                .and_then(|m| m.modes.iter().find(|mode| mode.is_current))
                .map(|mode| mode.id.clone())
                .unwrap_or_default();
            monitor_refs.push(MonitorRef { connector, mode_id });
        }
        logicals.push(LogicalMonitor {
            x: parts[0].as_i64().unwrap_or(0),
            y: parts[1].as_i64().unwrap_or(0),
            scale: parts[2].as_f64().unwrap_or(1.0),
            transform: parts[3].as_u64().unwrap_or(0) as u32,
            primary: parts[4].as_bool().unwrap_or(false),
            monitors: monitor_refs,
        });
    }
    if monitors.is_empty() || logicals.is_empty() {
        return fail("DisplayConfig не вернул ни одного монитора (сессия не Cinnamon Wayland?)");
    }
    Ok(DisplayState {
        serial,
        monitors,
        logicals,
    })
}

fn gv_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\'', "\\'")
}

fn gv_f64(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

fn apply_logicals(
    state: &DisplayState,
    logicals: &[LogicalMonitor],
    method: u32,
    timeout_ms: u64,
) -> PlatformResult<String> {
    let mut items = Vec::new();
    for lm in logicals {
        let mut monitor_items = Vec::new();
        for monitor_ref in &lm.monitors {
            if state
                .mode_by_id(&monitor_ref.connector, &monitor_ref.mode_id)
                .is_none()
            {
                return fail(format!(
                    "режим {} недоступен для {}",
                    monitor_ref.mode_id, monitor_ref.connector
                ));
            }
            monitor_items.push(format!(
                "('{}', '{}', @a{{sv}} {{}})",
                gv_escape(&monitor_ref.connector),
                gv_escape(&monitor_ref.mode_id)
            ));
        }
        items.push(format!(
            "({}, {}, {}, uint32 {}, {}, [{}])",
            lm.x,
            lm.y,
            gv_f64(lm.scale),
            lm.transform,
            if lm.primary { "true" } else { "false" },
            monitor_items.join(", ")
        ));
    }
    let arrangement = format!("[{}]", items.join(", "));
    let serial = state.serial.to_string();
    let method_s = method.to_string();
    let out = run_command(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.cinnamon.Muffin.DisplayConfig",
            "--object-path",
            "/org/cinnamon/Muffin/DisplayConfig",
            "--method",
            "org.cinnamon.Muffin.DisplayConfig.ApplyMonitorsConfig",
            &serial,
            &method_s,
            &arrangement,
            "@a{sv} {}",
        ],
        timeout_ms.max(3_000),
    )?;
    if !out.ok {
        return fail(format!(
            "ApplyMonitorsConfig отклонён Cinnamon: {}",
            truncate_chars(out.detail(), 600)
        ));
    }
    save_last_layout(state, logicals)?;
    Ok(out.stdout)
}

pub fn validate_scale(scale: f64) -> PlatformResult<()> {
    const ALLOWED: [f64; 4] = [1.0, 1.25, 1.5, 2.0];
    if ALLOWED.iter().any(|allowed| (allowed - scale).abs() < 1e-6) {
        Ok(())
    } else {
        fail(format!(
            "масштаб {scale} не поддерживается Cinnamon; допустимые масштабы: 1, 1.25, 1.5, 2"
        ))
    }
}

fn layout_settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

fn save_last_layout(state: &DisplayState, logicals: &[LogicalMonitor]) -> PlatformResult<()> {
    let saved: Vec<Value> = logicals
        .iter()
        .map(|lm| {
            json!({
                "x": lm.x,
                "y": lm.y,
                "scale": lm.scale,
                "transform": lm.transform,
                "primary": lm.primary,
                "monitors": lm.monitors.iter().map(|m| json!({
                    "connector": m.connector,
                    "mode_id": m.mode_id,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let path = layout_settings_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut root = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    if !root.is_object() {
        root = json!({});
    }
    root["display_last"] = json!({
        "serial": state.serial,
        "logicals": saved,
    });
    let text = serde_json::to_string_pretty(&root).map_err(|error| err(error.to_string()))?;
    fs::write(&path, text).map_err(|error| err(format!("не записан {}: {error}", path.display())))?;
    Ok(())
}

fn load_last_layout() -> PlatformResult<Vec<LogicalMonitor>> {
    let path = layout_settings_path();
    let text = fs::read_to_string(&path).map_err(|error| {
        err(format!(
            "сохранённой раскладки нет ({}: {error}); сначала примени раскладку через display",
            path.display()
        ))
    })?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| err(format!("не разобран {}: {error}", path.display())))?;
    let entries = root
        .get("display_last")
        .and_then(|v| v.get("logicals"))
        .and_then(Value::as_array)
        .ok_or_else(|| err("в settings.json нет display_last"))?;
    let mut logicals = Vec::new();
    for entry in entries {
        let mut monitors = Vec::new();
        for monitor in entry
            .get("monitors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let connector = monitor
                .get("connector")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mode_id = monitor
                .get("mode_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            monitors.push(MonitorRef { connector, mode_id });
        }
        logicals.push(LogicalMonitor {
            x: entry.get("x").and_then(Value::as_i64).unwrap_or(0),
            y: entry.get("y").and_then(Value::as_i64).unwrap_or(0),
            scale: entry.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
            transform: entry.get("transform").and_then(Value::as_u64).unwrap_or(0) as u32,
            primary: entry.get("primary").and_then(Value::as_bool).unwrap_or(false),
            monitors,
        });
    }
    if logicals.is_empty() {
        return fail("сохранённая раскладка пуста");
    }
    Ok(logicals)
}

/// DisplayConfig method: 2 = persistent (Mutter/Cinnamon enum).
const DISPLAY_PERSISTENT_METHOD: u32 = 2;

fn display_tool(action: &str, args: &Value) -> PlatformResult<String> {
    let action = action.to_lowercase();
    if action == "night_shift" {
        return display_night_shift(args);
    }
    if let Some(scale) = arg_f64(args, "scale") {
        validate_scale(scale)?;
    }
    let mut state = get_display_state()?;
    let views = display_views(&state);
    match action.as_str() {
        "list" | "" => {
            let mut lines = Vec::new();
            for view in &views {
                let degrees = match view.transform {
                    0 => 0,
                    1 => 90,
                    2 => 180,
                    3 => 270,
                    other => other as i64 * 90,
                };
                let resolutions: Vec<String> = {
                    let mut seen = Vec::new();
                    if let Some(monitor) = state.monitor(&view.connector) {
                        for mode in &monitor.modes {
                            let label = format!("{}x{}", mode.width, mode.height);
                            if !seen.contains(&label) {
                                seen.push(label);
                            }
                        }
                    }
                    seen
                };
                lines.push(format!(
                    "[{}] {} ({}){}\n    текущий режим: {}x{}@{:.2} Гц, масштаб {}, поворот {}°, позиция ({}, {}), логический размер {}x{}, primary={}\n    режимы: {}\n    допустимые масштабы Cinnamon: 1, 1.25, 1.5, 2",
                    view.index,
                    view.connector,
                    view.name,
                    if view.builtin { ", встроенный" } else { "" },
                    view.mode.width,
                    view.mode.height,
                    view.mode.refresh,
                    view.scale,
                    degrees,
                    view.x,
                    view.y,
                    view.logical_width,
                    view.logical_height,
                    view.primary,
                    truncate_chars(&resolutions.join(", "), 400),
                ));
            }
            Ok(format!(
                "Мониторов: {}. Источник: org.cinnamon.Muffin.DisplayConfig.\n{}",
                views.len(),
                lines.join("\n")
            ))
        }
        "set_mode" => {
            if let Some(scale) = arg_f64(args, "scale") {
                validate_scale(scale)?;
            }
            need_confirm(args, "display set_mode")?;
            let index = arg_u64(args, "display").unwrap_or(0) as usize;
            let view = views
                .get(index)
                .ok_or_else(|| err(format!("монитор с индексом {index} не найден (всего {})", views.len())))?
                .clone();
            let width = arg_i64(args, "width")
                .ok_or_else(|| err("display set_mode: width обязателен"))?;
            let height = arg_i64(args, "height")
                .ok_or_else(|| err("display set_mode: height обязателен"))?;
            let wanted_refresh = arg_f64(args, "refresh");
            let monitor = state
                .monitor(&view.connector)
                .ok_or_else(|| err(format!("монитор {} не найден в состоянии", view.connector)))?;
            let candidates: Vec<(String, f64)> = monitor
                .modes
                .iter()
                .filter(|mode| mode.width == width && mode.height == height)
                .map(|mode| (mode.id.clone(), mode.refresh))
                .collect();
            if candidates.is_empty() {
                let mut available: Vec<String> = monitor
                    .modes
                    .iter()
                    .map(|mode| format!("{}x{}@{:.2}", mode.width, mode.height, mode.refresh))
                    .collect();
                available.sort();
                available.dedup();
                return fail(format!(
                    "режим {width}x{height} недоступен для {}; доступные: {}",
                    view.connector,
                    truncate_chars(&available.join(", "), 600)
                ));
            }
            let chosen = match wanted_refresh {
                Some(refresh) => candidates
                    .iter()
                    .min_by(|a, b| {
                        (a.1 - refresh)
                            .abs()
                            .partial_cmp(&(b.1 - refresh).abs())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .cloned(),
                None => candidates
                    .iter()
                    .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                    .cloned(),
            }
            .ok_or_else(|| err(format!("режим {width}x{height} недоступен для {}", view.connector)))?;
            for lm in &mut state.logicals {
                for monitor_ref in &mut lm.monitors {
                    if monitor_ref.connector == view.connector {
                        monitor_ref.mode_id = chosen.0.clone();
                    }
                }
                if lm.monitors.iter().any(|m| m.connector == view.connector) {
                    if let Some(scale) = arg_f64(args, "scale") {
                        lm.scale = scale;
                    }
                }
            }
            apply_logicals(&state, &state.logicals, DISPLAY_PERSISTENT_METHOD, 5_000)?;
            Ok(format!(
                "Режим {} установлен: {} ({:.2} Гц), масштаб {}",
                view.connector, chosen.0, chosen.1, lm_scale_after(&state, &view.connector).unwrap_or(view.scale)
            ))
        }
        "arrangement" => {
            if let Some(scale) = arg_f64(args, "scale") {
                validate_scale(scale)?;
            }
            need_confirm(args, "display arrangement")?;
            let index = arg_u64(args, "display").unwrap_or(0) as usize;
            let view = views
                .get(index)
                .ok_or_else(|| err(format!("монитор с индексом {index} не найден")))?
                .clone();
            let x = arg_i64(args, "x").ok_or_else(|| err("display arrangement: x обязателен"))?;
            let y = arg_i64(args, "y").ok_or_else(|| err("display arrangement: y обязателен"))?;
            for lm in &mut state.logicals {
                if lm.monitors.iter().any(|m| m.connector == view.connector) {
                    lm.x = x;
                    lm.y = y;
                    if let Some(scale) = arg_f64(args, "scale") {
                        lm.scale = scale;
                    }
                }
            }
            apply_logicals(&state, &state.logicals, DISPLAY_PERSISTENT_METHOD, 5_000)?;
            Ok(format!("Раскладка обновлена: {} -> ({x}, {y})", view.connector))
        }
        "rotate" => {
            need_confirm(args, "display rotate")?;
            let index = arg_u64(args, "display").unwrap_or(0) as usize;
            let view = views
                .get(index)
                .ok_or_else(|| err(format!("монитор с индексом {index} не найден")))?
                .clone();
            let degrees = arg_i64(args, "degrees")
                .ok_or_else(|| err("display rotate: degrees обязателен (0 | 90 | 180 | 270)"))?;
            let transform = match degrees {
                0 => 0,
                90 => 1,
                180 => 2,
                270 => 3,
                other => {
                    return fail(format!(
                        "display rotate: недопустимый угол {other}; допустимые: 0, 90, 180, 270"
                    ))
                }
            };
            for lm in &mut state.logicals {
                if lm.monitors.iter().any(|m| m.connector == view.connector) {
                    lm.transform = transform;
                }
            }
            apply_logicals(&state, &state.logicals, DISPLAY_PERSISTENT_METHOD, 5_000)?;
            Ok(format!("Поворот {} установлен: {degrees}°", view.connector))
        }
        "mirror" => {
            if let Some(scale) = arg_f64(args, "scale") {
                validate_scale(scale)?;
            }
            need_confirm(args, "display mirror")?;
            let value = args.get("value");
            let on = match value {
                Some(Value::Bool(flag)) => *flag,
                Some(Value::String(text)) => matches!(text.to_lowercase().as_str(), "on" | "true" | "1" | "вкл"),
                Some(Value::Number(number)) => number.as_i64().unwrap_or(0) != 0,
                None => return fail("display mirror: value (on/off) обязателен"),
                _ => return fail("display mirror: value должен быть on/off"),
            };
            let index = arg_u64(args, "display").unwrap_or(0) as usize;
            let target = views
                .get(index)
                .ok_or_else(|| err(format!("монитор с индексом {index} не найден")))?
                .clone();
            let master_index = arg_u64(args, "master").unwrap_or(0) as usize;
            let master_connector = views
                .get(master_index)
                .ok_or_else(|| err(format!("master-монитор с индексом {master_index} не найден")))?
                .connector
                .clone();
            if on {
                if target.connector == master_connector {
                    return fail("display mirror: нельзя зеркалировать монитор на самого себя");
                }
                let Some(target_ref_master) = state
                    .logicals
                    .iter()
                    .find(|lm| lm.monitors.iter().any(|m| m.connector == target.connector))
                    .and_then(|lm| lm.monitors.iter().find(|m| m.connector == target.connector).cloned())
                else {
                    return fail(format!("монитор {} не найден в текущей раскладке", target.connector));
                };
                state
                    .logicals
                    .retain(|lm| !lm.monitors.iter().any(|m| m.connector == target.connector));
                let Some(master_lm) = state
                    .logicals
                    .iter_mut()
                    .find(|lm| lm.monitors.iter().any(|m| m.connector == master_connector))
                else {
                    return fail("мастер-монитор не найден в раскладке");
                };
                master_lm.monitors.push(target_ref_master);
                apply_logicals(&state, &state.logicals, DISPLAY_PERSISTENT_METHOD, 5_000)?;
                Ok(format!("Зеркало включено: {} = {}", target.connector, master_connector))
            } else {
                let is_mirrored = state
                    .logicals
                    .iter()
                    .any(|lm| lm.monitors.len() > 1 && lm.monitors.iter().any(|m| m.connector == target.connector));
                if !is_mirrored {
                    return fail(format!("монитор {} не находится в зеркальной группе", target.connector));
                }
                let Some(monitor_ref) = state
                    .logicals
                    .iter()
                    .flat_map(|lm| lm.monitors.iter())
                    .find(|m| m.connector == target.connector)
                    .cloned()
                else {
                    return fail("не найден целевой монитор");
                };
                let Some(group) = state
                    .logicals
                    .iter_mut()
                    .find(|lm| lm.monitors.iter().any(|m| m.connector == target.connector))
                else {
                    return fail("не найдена зеркальная группа");
                };
                group.monitors.retain(|m| m.connector != target.connector);
                // Find master logical entry after removal
                let master_lm = state
                    .logicals
                    .iter()
                    .find(|lm| lm.monitors.iter().any(|m| m.connector == master_connector))
                    .cloned()
                    .ok_or_else(|| err("мастер-монитор не найден"))?;
                let (mw, _) = logical_size_for(&state, &master_lm);
                let new_lm = LogicalMonitor {
                    x: master_lm.x + mw,
                    y: master_lm.y,
                    scale: master_lm.scale,
                    transform: 0,
                    primary: false,
                    monitors: vec![monitor_ref],
                };
                state.logicals.push(new_lm);
                apply_logicals(&state, &state.logicals, DISPLAY_PERSISTENT_METHOD, 5_000)?;
                Ok(format!("Зеркало выключено: {} вынесен справа от {}", target.connector, master_connector))
            }
        }
        "restore_last" => {
            if let Some(scale) = arg_f64(args, "scale") {
                validate_scale(scale)?;
            }
            let saved = load_last_layout()?;
            need_confirm(args, "display restore_last")?;
            let mut missing = Vec::new();
            for lm in &saved {
                for monitor_ref in &lm.monitors {
                    if state.monitor(&monitor_ref.connector).is_none() {
                        missing.push(format!("{} (монитор не подключён)", monitor_ref.connector));
                    } else if state
                        .mode_by_id(&monitor_ref.connector, &monitor_ref.mode_id)
                        .is_none()
                    {
                        missing.push(format!("{}: режим {}", monitor_ref.connector, monitor_ref.mode_id));
                    }
                }
            }
            if !missing.is_empty() {
                return fail(format!(
                    "последняя раскладка недоступна: {}",
                    missing.join("; ")
                ));
            }
            apply_logicals(&state, &saved, DISPLAY_PERSISTENT_METHOD, 5_000)?;
            Ok("Последняя сохранённая раскладка восстановлена.".into())
        }
        other => fail(format!(
            "display: неизвестное действие {other}; доступно: list, set_mode, arrangement, mirror, rotate, night_shift, restore_last"
        )),
    }
}

fn lm_scale_after(state: &DisplayState, connector: &str) -> Option<f64> {
    state
        .logicals
        .iter()
        .find(|lm| lm.monitors.iter().any(|m| m.connector == connector))
        .map(|lm| lm.scale)
}

fn display_night_shift(args: &Value) -> PlatformResult<String> {
    need_confirm(args, "display night_shift")?;
    require_tool("gsettings", "sudo apt install libglib2.0-bin")?;
    let scheme = "org.cinnamon.settings-daemon.plugins.color";
    let value = args.get("value").or_else(|| args.get("on"));
    let Some(value) = value else {
        return fail("display night_shift: нужен value (on/off или 0..100)");
    };
    match value {
        Value::Bool(flag) => {
            let enabled = if *flag { "true" } else { "false" };
            run_ok("gsettings", &["set", scheme, "night-light-enabled", enabled], DEFAULT_TIMEOUT_MS)?;
            Ok(format!("Ночной режим: {enabled}"))
        }
        Value::Number(number) => {
            let percent = number.as_f64().unwrap_or(0.0);
            if !(0.0..=100.0).contains(&percent) {
                return fail("display night_shift: value должен быть 0..100 или on/off");
            }
            let kelvin = (6500.0 - percent * 38.0).round().clamp(2700.0, 6500.0) as u32;
            run_ok("gsettings", &["set", scheme, "night-light-temperature", &format!("uint32 {kelvin}")], DEFAULT_TIMEOUT_MS)?;
            run_ok("gsettings", &["set", scheme, "night-light-enabled", "true"], DEFAULT_TIMEOUT_MS)?;
            Ok(format!("Ночной режим включён: {percent}% (температура {kelvin} K)"))
        }
        Value::String(text) => {
            let lower = text.trim().to_lowercase();
            let enabled = match lower.as_str() {
                "on" | "true" | "1" | "вкл" => "true",
                "off" | "false" | "0" | "выкл" => "false",
                _ => {
                    return fail(format!(
                        "display night_shift: value «{text}» не распознан (on/off или 0..100)"
                    ))
                }
            };
            run_ok("gsettings", &["set", scheme, "night-light-enabled", enabled], DEFAULT_TIMEOUT_MS)?;
            Ok(format!("Ночной режим: {enabled}"))
        }
        _ => fail("display night_shift: value должен быть on/off или 0..100"),
    }
}

// ---------------------------------------------------------------------------
// Screenshot / OCR
// ---------------------------------------------------------------------------

fn timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn screenshot_output_path(args: &Value) -> PlatformResult<PathBuf> {
    if let Some(raw) = arg_str(args, "save_to") {
        let mut path = PathBuf::from(raw);
        if path.extension().map(|e| e != "png").unwrap_or(true) {
            path.set_extension("png");
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|error| err(format!("не создана папка {}: {error}", parent.display())))?;
            }
        }
        return Ok(path);
    }
    let dir = data_dir().join("artifacts").join("screenshots");
    fs::create_dir_all(&dir)
        .map_err(|error| err(format!("не создана папка {}: {error}", dir.display())))?;
    let seq = SCREENSHOT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(dir.join(format!("{}-{}.png", timestamp_ms(), seq)))
}

fn capture_full(path: &Path) -> PlatformResult<()> {
    let path_str = path.to_string_lossy().into_owned();
    if which("gdbus").is_some() {
        let out = run_command(
            "gdbus",
            &[
                "call",
                "--session",
                "--dest",
                "org.cinnamon.Screenshot",
                "--object-path",
                "/org/cinnamon/Screenshot",
                "--method",
                "org.cinnamon.Screenshot.Screenshot",
                "false",
                &path_str,
                "false",
            ],
            5_000,
        )?;
        if out.ok && out.stdout.contains("(true") && path.is_file() {
            return Ok(());
        }
        if out.ok && out.stdout.contains("(false") {
            return fail(format!(
                "org.cinnamon.Screenshot вернул ошибку: {}",
                truncate_chars(&out.stdout, 300)
            ));
        }
    }
    if which("cinnamon-screenshot").is_some() {
        let out = run_command("cinnamon-screenshot", &["-f", &path_str], 5_000)?;
        if out.ok && path.is_file() {
            return Ok(());
        }
        return fail(format!(
            "cinnamon-screenshot не снял экран: {}",
            truncate_chars(out.detail(), 300)
        ));
    }
    fail("снимок экрана недоступен: нет org.cinnamon.Screenshot и cinnamon-screenshot")
}

fn capture_window(path: &Path, window_id: u64) -> PlatformResult<()> {
    let path_str = path.to_string_lossy().into_owned();
    let id_s = window_id.to_string();
    if which("gdbus").is_none() {
        return fail("снимок окна недоступен: нет gdbus/org.cinnamon.Screenshot");
    }
    let out = run_command(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.cinnamon.Screenshot",
            "--object-path",
            "/org/cinnamon/Screenshot",
            "--method",
            "org.cinnamon.Screenshot.ScreenshotWindowById",
            &id_s,
            "false",
            "false",
            &path_str,
            "false",
        ],
        5_000,
    )?;
    if out.ok && out.stdout.contains("(true") && path.is_file() {
        Ok(())
    } else {
        fail(format!(
            "ScreenshotWindowById({window_id}) не сработал: {}",
            truncate_chars(
                out.detail(),
                400
            )
        ))
    }
}

fn clip_to_pixels(
    image_width: u32,
    image_height: u32,
    clip: (i64, i64, i64, i64),
) -> PlatformResult<(u32, u32, u32, u32)> {
    if clip.2 <= 0 || clip.3 <= 0 {
        return fail("clip: width и height должны быть положительными");
    }
    let state = get_display_state()?;
    let (min_x, min_y, bbox_w, bbox_h) = logical_bbox(&state);
    let sx = image_width as f64 / bbox_w;
    let sy = image_height as f64 / bbox_h;
    let px = ((clip.0 as f64 - min_x) * sx).round() as i64;
    let py = ((clip.1 as f64 - min_y) * sy).round() as i64;
    let pw = (clip.2 as f64 * sx).round() as i64;
    let ph = (clip.3 as f64 * sy).round() as i64;
    let x = px.clamp(0, image_width as i64) as u32;
    let y = py.clamp(0, image_height as i64) as u32;
    let w = pw.clamp(0, (image_width as i64 - x as i64).max(0)) as u32;
    let h = ph.clamp(0, (image_height as i64 - y as i64).max(0)) as u32;
    if w == 0 || h == 0 {
        return fail(format!(
            "clip ({}, {}, {}x{}) вне экрана (логический размер {}x{}; снимок {}x{})",
            clip.0, clip.1, clip.2, clip.3, bbox_w, bbox_h, image_width, image_height
        ));
    }
    Ok((x, y, w, h))
}

fn process_captured_image(args: &Value, path: &Path) -> PlatformResult<()> {
    let clip = args.get("clip").and_then(Value::as_object).map(|map| {
        (
            map.get("x").and_then(Value::as_i64).unwrap_or(0),
            map.get("y").and_then(Value::as_i64).unwrap_or(0),
            map.get("width")
                .or_else(|| map.get("w"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            map.get("height")
                .or_else(|| map.get("h"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    });
    let scale_down = arg_f64(args, "scale_down");
    let max_height = arg_u64(args, "max_height").map(|v| v as u32);
    if clip.is_none() && scale_down.is_none() && max_height.is_none() {
        return Ok(());
    }
    let mut image = image::open(path)
        .map_err(|error| err(format!("не открыт снимок {}: {error}", path.display())))?;
    if let Some(rect) = clip {
        let (x, y, w, h) = clip_to_pixels(image.width(), image.height(), rect)?;
        image = image.crop_imm(x, y, w, h);
    }
    if let Some(scale) = scale_down {
        if !(0.0 < scale && scale <= 1.0) {
            return fail("scale_down должен быть в диапазоне 0..1");
        }
        let width = ((image.width() as f64 * scale).round() as u32).max(1);
        let height = ((image.height() as f64 * scale).round() as u32).max(1);
        image = image.resize_exact(width, height, image::imageops::FilterType::Lanczos3);
    }
    if let Some(max_h) = max_height {
        if max_h == 0 {
            return fail("max_height должен быть положительным");
        }
        if image.height() > max_h {
            let ratio = max_h as f64 / image.height() as f64;
            let width = ((image.width() as f64 * ratio).round() as u32).max(1);
            image = image.resize_exact(width, max_h, image::imageops::FilterType::Lanczos3);
        }
    }
    image
        .save(path)
        .map_err(|error| err(format!("не сохранён снимок {}: {error}", path.display())))?;
    Ok(())
}

/// Full-screen captures come back at the compositor's legacy buffer scale
/// (2x on this rig), which makes multi-monitor PNGs 20+ MB. Downscale the
/// full frame to the logical desktop size; clip/OCR coordinate mapping works
/// unchanged because it derives its factor from image size and logical bbox.
fn downscale_full_screenshot(path: &Path) -> PlatformResult<()> {
    let Ok(state) = get_display_state() else { return Ok(()); };
    let (_, _, bbox_w, bbox_h) = logical_bbox(&state);
    let (width, height) = image::image_dimensions(path)
        .map_err(|error| err(format!("не открыт снимок {}: {error}", path.display())))?;
    if width == 0 || height == 0 {
        return Ok(());
    }
    let factor = (width as f64 / bbox_w).max(height as f64 / bbox_h);
    if factor <= 1.05 {
        return Ok(());
    }
    let target_w = (width as f64 / factor).round().max(1.0) as u32;
    let target_h = (height as f64 / factor).round().max(1.0) as u32;
    let image = image::open(path).map_err(|error| err(format!("не открыт снимок {}: {error}", path.display())))?;
    image
        .resize(target_w, target_h, image::imageops::FilterType::Lanczos3)
        .save(path)
        .map_err(|error| err(format!("не сохранён снимок {}: {error}", path.display())))?;
    Ok(())
}

fn screenshot_impl(args: &Value) -> PlatformResult<String> {
    if arg_str(args, "window").is_some() && args.get("window_id").and_then(Value::as_u64).is_none() {
        return fail(
            "screenshot window: поиск окна по заголовку недоступен под Wayland (Cinnamon Wayland не публикует список окон); используй window_id или сними весь экран",
        );
    }
    let window_id = args.get("window_id").and_then(Value::as_u64);
    let stream = args.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if stream {
        let duration_ms = arg_u64(args, "duration_ms").unwrap_or(3_000).min(10_000).max(200);
        let interval_ms = arg_u64(args, "interval_ms").unwrap_or(500).clamp(200, 5_000);
        let max_frames = ((duration_ms / interval_ms).max(1) as usize).min(20);
        let base = screenshot_output_path(args)?;
        let started = Instant::now();
        let mut paths = Vec::new();
        for frame in 0..max_frames {
            if started.elapsed().as_millis() as u64 >= duration_ms {
                break;
            }
            let frame_path = if max_frames > 1 {
                let stem = base
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "frame".into());
                base.with_file_name(format!("{stem}_{frame:03}.png"))
            } else {
                base.clone()
            };
            if let Some(id) = window_id {
                capture_window(&frame_path, id)?;
            } else {
                capture_full(&frame_path)?;
                downscale_full_screenshot(&frame_path)?;
            }
            process_captured_image(args, &frame_path)?;
            paths.push(frame_path.display().to_string());
            if frame + 1 < max_frames {
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
        }
        return Ok(format!(
            "stream: кадров {}\n{}",
            paths.len(),
            paths.join("\n")
        ));
    }
    let path = screenshot_output_path(args)?;
    if let Some(id) = window_id {
        capture_window(&path, id)?;
    } else {
        capture_full(&path)?;
        downscale_full_screenshot(&path)?;
    }
    process_captured_image(args, &path)?;
    Ok(path.display().to_string())
}

fn tesseract_lang(langs: &[String]) -> String {
    let mut codes = Vec::new();
    for lang in langs {
        let trimmed = lang.trim().to_lowercase();
        if trimmed.is_empty() {
            continue;
        }
        let code = match trimmed.as_str() {
            "ru" | "rus" => "rus".to_string(),
            "en" | "eng" => "eng".to_string(),
            other => other.to_string(),
        };
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    if codes.is_empty() {
        "rus+eng".into()
    } else {
        codes.join("+")
    }
}

fn ocr_impl(args: &Value) -> PlatformResult<String> {
    if which("tesseract").is_none() {
        return fail(
            "tesseract не установлен: sudo apt install tesseract-ocr tesseract-ocr-rus",
        );
    }
    let path = arg_str(args, "path").ok_or_else(|| err("ocr: path обязателен"))?;
    let path_obj = Path::new(path);
    if !path_obj.is_file() {
        return fail(format!("ocr: файл не найден: {path}"));
    }
    let langs: Vec<String> = args
        .get("lang")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_else(|| vec!["ru".into(), "en".into()]);
    let lang = tesseract_lang(&langs);
    let coords = args.get("coords").and_then(Value::as_bool).unwrap_or(false);
    let hit = args.get("hit").and_then(Value::as_bool).unwrap_or(false);
    if !coords && !hit {
        let out = run_ok(
            "tesseract",
            &[path, "stdout", "-l", &lang, "--psm", "3"],
            15_000,
        )?;
        return Ok(if out.trim().is_empty() {
            "(текст не распознан)".into()
        } else {
            out.trim().to_string()
        });
    }
    let tsv = run_ok(
        "tesseract",
        &[path, "stdout", "-l", &lang, "--psm", "3", "tsv"],
        15_000,
    )?;
    let mut plain_lines = Vec::new();
    let mut boxes = Vec::new();
    let image_dims = image::image_dimensions(path).ok();
    let state = if hit { get_display_state().ok() } else { None };
    for line in tsv.lines() {
        let columns: Vec<&str> = line.split('\t').collect();
        if columns.len() < 12 {
            continue;
        }
        if columns[0] == "level" || columns[0] != "5" {
            continue;
        }
        let text = columns[11].trim();
        if text.is_empty() {
            continue;
        }
        let left: i64 = columns[6].parse().unwrap_or(0);
        let top: i64 = columns[7].parse().unwrap_or(0);
        let width: i64 = columns[8].parse().unwrap_or(0);
        let height: i64 = columns[9].parse().unwrap_or(0);
        let conf: f64 = columns[10].parse().unwrap_or(0.0);
        if conf < 0.0 {
            continue;
        }
        let mut row = format!(
            "text={text} x={left} y={top} w={width} h={height} conf={conf:.0}"
        );
        if hit {
            if let (Some((img_w, img_h)), Some(state)) = (image_dims, state.as_ref()) {
                let (min_x, min_y, bbox_w, bbox_h) = logical_bbox(state);
                let (sx, sy) = if let Some(display_index) = arg_u64(args, "display") {
                    let views = display_views(state);
                    if let Some(view) = views.get(display_index as usize) {
                        (
                            img_w as f64 / view.logical_width.max(1) as f64,
                            img_h as f64 / view.logical_height.max(1) as f64,
                        )
                    } else {
                        (img_w as f64 / bbox_w, img_h as f64 / bbox_h)
                    }
                } else {
                    (img_w as f64 / bbox_w, img_h as f64 / bbox_h)
                };
                let center_px = left as f64 + width as f64 / 2.0;
                let center_py = top as f64 + height as f64 / 2.0;
                let screen_x = min_x + center_px / sx;
                let screen_y = min_y + center_py / sy;
                row.push_str(&format!(
                    " center_screen={:.0},{:.0}",
                    screen_x.round(),
                    screen_y.round()
                ));
            }
        }
        boxes.push(row);
        plain_lines.push(text.to_string());
    }
    let mut output = plain_lines.join(" ");
    if coords || hit {
        output.push_str("\n\n[pixel boxes]\n");
        output.push_str(&boxes.join("\n"));
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

/// Run `wl-copy` with data on stdin. wl-copy can either exit quickly (daemonized
/// owner) or stay alive holding the selection; in both cases success is confirmed
/// by the clipboard announcing its types, without waiting for the daemon to exit.
fn limit_clipboard_output(text: String) -> String {
    const LIMIT: usize = 200_000;
    if text.len() <= LIMIT {
        return text;
    }
    let mut cut = String::from_utf8_lossy(&text.as_bytes()[..LIMIT]).into_owned();
    cut.push_str("\n[обрезано: буфер больше 200 КБ]");
    cut
}

fn wl_copy_apply(args: &[&str], input: Option<&[u8]>, expect_types: bool) -> PlatformResult<()> {
    let mut child = Command::new("wl-copy")
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| err(format!("не удалось запустить wl-copy: {error}")))?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(data);
    }
    let started = Instant::now();
    let mut exited_success = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return fail(format!("wl-copy завершился с ошибкой (код {:?})", status.code()));
                }
                exited_success = true;
                break;
            }
            Ok(None) => {
                if started.elapsed().as_millis() >= 1_000 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return fail(format!("wl-copy: {error}")),
        }
    }
    if !exited_success {
        if expect_types {
            let mut ready = false;
            for _ in 0..12 {
                if let Ok(out) = run_command("wl-paste", &["--list-types"], 600) {
                    if out.ok && !out.stdout.trim().is_empty() {
                        ready = true;
                        break;
                    }
                }
                if let Ok(Some(status)) = child.try_wait() {
                    if status.success() {
                        ready = true;
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !ready {
                let _ = child.kill();
                let _ = child.wait();
                return fail("wl-copy не установил буфер обмена (типы не появились)");
            }
        }
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(())
}

fn clipboard_impl(action: &str, text: Option<&str>) -> PlatformResult<String> {
    let action = action.to_lowercase();
    let wayland = session_is_wayland() && which("wl-copy").is_some() && which("wl-paste").is_some();
    if wayland {
        match action.as_str() {
            "read" | "" => {
                let out = run_command("wl-paste", &["--no-newline"], 3_000)?;
                if !out.ok {
                    return fail(format!(
                        "wl-paste не прочитал буфер: {}",
                        truncate_chars(out.detail(), 300)
                    ));
                }
                Ok(limit_clipboard_output(out.stdout))
            }
            "write" => {
                let text = text.ok_or_else(|| err("clipboard write: text обязателен"))?;
                wl_copy_apply(&[], Some(text.as_bytes()), true)?;
                Ok(format!("Записано в буфер: {} символов.", text.chars().count()))
            }
            "types" => {
                let out = run_command("wl-paste", &["--list-types"], 3_000)?;
                if !out.ok {
                    return fail(format!("wl-paste --list-types: {}", truncate_chars(&out.stderr, 300)));
                }
                if out.stdout.trim().is_empty() {
                    Ok("Буфер пуст (типов нет).".into())
                } else {
                    Ok(out.stdout)
                }
            }
            "clear" => {
                wl_copy_apply(&["--clear"], None, false)?;
                Ok("Буфер очищен.".into())
            }
            other => fail(format!("clipboard: неизвестное действие {other}; action: read | write | types | clear")),
        }
    } else if which("xclip").is_some() {
        match action.as_str() {
            "read" | "" => {
                let out = run_command("xclip", &["-selection", "clipboard", "-o"], 3_000)?;
                if !out.ok {
                    return fail(format!("xclip не прочитал буфер: {}", truncate_chars(&out.stderr, 300)));
                }
                Ok(limit_clipboard_output(out.stdout))
            }
            "write" => {
                let text = text.ok_or_else(|| err("clipboard write: text обязателен"))?;
                let out = run_with_input("xclip", &["-selection", "clipboard", "-i"], text.as_bytes(), 3_000)?;
                if !out.ok {
                    return fail(format!("xclip не записал буфер (код {:?})", out.code));
                }
                Ok(format!("Записано в буфер: {} символов.", text.chars().count()))
            }
            "types" => {
                let out = run_command("xclip", &["-selection", "clipboard", "-o", "-t", "TARGETS"], 3_000)?;
                if !out.ok {
                    return fail(format!("xclip TARGETS: {}", truncate_chars(&out.stderr, 300)));
                }
                Ok(out.stdout)
            }
            "clear" => {
                let out = run_with_input("xclip", &["-selection", "clipboard", "-i"], b"", 2_000)?;
                if !out.ok {
                    return fail(format!("xclip clear (код {:?})", out.code));
                }
                Ok("Буфер очищен.".into())
            }
            other => fail(format!("clipboard: неизвестное действие {other}; action: read | write | types | clear")),
        }
    } else {
        fail("буфер обмена недоступен: нужен wl-clipboard (Wayland) или xclip (X11): sudo apt install wl-clipboard xclip")
    }
}

// ---------------------------------------------------------------------------
// AT-SPI helper
// ---------------------------------------------------------------------------

fn embedded_helper_path(file_name: &str, wanted: &str) -> PlatformResult<PathBuf> {
    let dir = data_dir().join("bin");
    fs::create_dir_all(&dir)
        .map_err(|error| err(format!("не создана папка {}: {error}", dir.display())))?;
    let path = dir.join(file_name);
    let current = fs::read_to_string(&path).unwrap_or_default();
    if current != wanted {
        fs::write(&path, wanted)
            .map_err(|error| err(format!("не записан {}: {error}", path.display())))?;
    }
    Ok(path)
}

fn atspi_script_path() -> PlatformResult<PathBuf> {
    embedded_helper_path("atspi_helper.py", include_str!("linux/atspi_helper.py"))
}

fn atspi_run(args: &[String], timeout_ms: u64) -> PlatformResult<String> {
    require_tool("python3", "sudo apt install python3")?;
    let script = atspi_script_path()?;
    let mut owned: Vec<String> = vec![script.to_string_lossy().into_owned()];
    owned.extend(args.iter().cloned());
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let out = run_command("python3", &refs, timeout_ms)?;
    if !out.ok {
        let message = if out.stderr.trim().is_empty() {
            out.stdout
        } else {
            out.stderr
        };
        return fail(truncate_chars(message.trim(), 800));
    }
    Ok(out.stdout)
}

fn atspi_json(args: &[String], timeout_ms: u64) -> PlatformResult<Value> {
    let text = atspi_run(args, timeout_ms)?;
    serde_json::from_str(&text).map_err(|error| err(format!("AT-SPI helper вернул не JSON: {error}")))
}

fn app_selector(args: &Value) -> Vec<String> {
    if let Some(pid) = args.get("pid").and_then(Value::as_i64) {
        return vec!["--pid".into(), pid.to_string()];
    }
    if let Some(app) = arg_str(args, "app") {
        return vec!["--app".into(), app.to_string()];
    }
    vec!["--front".into()]
}

fn active_app_check(args: &Value) -> PlatformResult<()> {
    let Some(expected) = arg_str(args, "expect_frontmost") else {
        return Ok(());
    };
    let payload = atspi_json(&["apps".into(), "--active".into()], 3_000)?;
    let apps = payload
        .get("apps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if apps.is_empty() {
        return fail(format!(
            "expect_frontmost: активное приложение не определено через AT-SPI (ожидалось «{expected}»); действие не отправлено"
        ));
    }
    let expected_lower = expected.to_lowercase();
    let matched = apps.iter().any(|app| {
        app.get("name")
            .and_then(Value::as_str)
            .map(|name| name.to_lowercase().contains(&expected_lower) || expected_lower.contains(&name.to_lowercase()))
            .unwrap_or(false)
    });
    if matched {
        Ok(())
    } else {
        let names: Vec<String> = apps
            .iter()
            .filter_map(|app| app.get("name").and_then(Value::as_str).map(str::to_string))
            .collect();
        fail(format!(
            "expect_frontmost: ожидалось «{expected}», а активно: {}; действие не отправлено",
            names.join(", ")
        ))
    }
}

fn format_nodes(payload: &Value) -> String {
    let nodes = payload
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines = Vec::new();
    if let Some(app) = payload.get("app").and_then(Value::as_str) {
        if !app.is_empty() {
            lines.push(format!(
                "AT-SPI приложение: {app} (pid {})",
                payload.get("pid").and_then(Value::as_i64).unwrap_or(0)
            ));
        }
    }
    for node in nodes {
        let path: Vec<String> = node
            .get("path")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(|v| v.to_string()).collect())
            .unwrap_or_default();
        let depth = path.len().saturating_sub(2);
        let indent = "  ".repeat(depth);
        let role = node.get("role").and_then(Value::as_str).unwrap_or("?");
        let name = node.get("name").and_then(Value::as_str).unwrap_or("");
        let bounds = node.get("bounds").filter(|b| !b.is_null()).map(|b| {
            format!(
                " x={} y={} w={} h={}",
                b.get("x").and_then(Value::as_i64).unwrap_or(0),
                b.get("y").and_then(Value::as_i64).unwrap_or(0),
                b.get("w").and_then(Value::as_i64).unwrap_or(0),
                b.get("h").and_then(Value::as_i64).unwrap_or(0),
            )
        }).unwrap_or_default();
        let states: Vec<String> = node
            .get("states")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let children = node.get("children_count").and_then(Value::as_i64).unwrap_or(0);
        lines.push(format!(
            "{indent}[{}] {role} \"{}\"{} states=[{}] children={children}",
            path.join(","),
            name,
            bounds,
            states.join(",")
        ));
    }
    if payload.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
        lines.push("…[список обрезан лимитом]".into());
    }
    if lines.is_empty() {
        lines.push("Узлов нет.".into());
    }
    lines.join("\n")
}

fn path_arg(args: &Value) -> PlatformResult<String> {
    let items = args
        .get("path")
        .and_then(Value::as_array)
        .ok_or_else(|| err("path обязателен: массив индексов из ui tree/find"))?;
    if items.is_empty() {
        return fail("path пуст: нужен массив индексов из ui tree/find");
    }
    let parts: Vec<String> = items.iter().map(|v| v.to_string()).collect();
    Ok(parts.join(","))
}

fn ui_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "tree" => {
            let depth = arg_u64(args, "depth").unwrap_or(3).min(8);
            let max_nodes = arg_u64(args, "max_nodes").unwrap_or(2_000).clamp(1, 5_000);
            let mut cli = vec!["tree".to_string()];
            cli.extend(app_selector(args));
            cli.extend([
                "--depth".into(),
                depth.to_string(),
                "--max-nodes".into(),
                max_nodes.to_string(),
            ]);
            let payload = atspi_json(&cli, 6_000)?;
            Ok(format_nodes(&payload))
        }
        "find" => {
            let query = arg_str(args, "query").ok_or_else(|| err("ui find: query обязателен"))?;
            let limit = arg_u64(args, "limit").unwrap_or(20).clamp(1, 200);
            let depth = arg_u64(args, "depth").unwrap_or(8).min(8);
            let max_nodes = arg_u64(args, "max_nodes").unwrap_or(2_000).clamp(1, 5_000);
            let mut cli = vec!["find".to_string()];
            cli.extend(app_selector(args));
            cli.extend([
                "--query".into(),
                query.to_string(),
                "--limit".into(),
                limit.to_string(),
                "--depth".into(),
                depth.to_string(),
                "--max-nodes".into(),
                max_nodes.to_string(),
            ]);
            if args.get("regex").and_then(Value::as_bool).unwrap_or(false) {
                cli.push("--regex".into());
            }
            let payload = atspi_json(&cli, 6_000)?;
            let total = payload.get("total").and_then(Value::as_i64).unwrap_or(0);
            let found = payload
                .get("nodes")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let mut out = format_nodes(&payload);
            if total > found as i64 {
                out.push_str(&format!("\n…[найдено {total}, показаны первые {found}]"));
            }
            Ok(out)
        }
        "click" => {
            active_app_check(args)?;
            let path = path_arg(args)?;
            let payload = atspi_json(
                &["click".into(), "--path".into(), path.clone()],
                5_000,
            )?;
            let node = payload.get("node");
            let role = node.and_then(|n| n.get("role")).and_then(Value::as_str).unwrap_or("?");
            let name = node.and_then(|n| n.get("name")).and_then(Value::as_str).unwrap_or("");
            Ok(format!("Клик выполнен: {role} «{name}» (path {path})"))
        }
        "set_value" => {
            let path = path_arg(args)?;
            let value = args
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| err("ui set_value: value обязателен"))?;
            let payload = atspi_json(
                &[
                    "set_value".into(),
                    "--path".into(),
                    path.clone(),
                    "--value".into(),
                    value.to_string(),
                ],
                5_000,
            )?;
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("value");
            Ok(format!("Значение установлено (path {path}, способ {method})."))
        }
        "focus" => {
            let path = path_arg(args)?;
            atspi_json(&["focus".into(), "--path".into(), path.clone()], 5_000)?;
            Ok(format!("Фокус установлен (path {path})."))
        }
        "menu_list" => {
            let mut cli = vec!["menu_list".to_string()];
            if args.get("pid").and_then(Value::as_i64).is_some() || arg_str(args, "app").is_some() {
                cli.extend(app_selector(args));
            }
            cli.extend([
                "--depth".into(),
                "6".into(),
                "--max-nodes".into(),
                "4000".into(),
            ]);
            let payload = atspi_json(&cli, 6_000)?;
            let menus = payload
                .get("menus")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if menus.is_empty() {
                return fail("глобальное меню Cinnamon недоступно через AT-SPI (меню не найдено)");
            }
            let mut lines = Vec::new();
            for node in menus {
                let path: Vec<String> = node
                    .get("path")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().map(|v| v.to_string()).collect())
                    .unwrap_or_default();
                let role = node.get("role").and_then(Value::as_str).unwrap_or("?");
                let name = node.get("name").and_then(Value::as_str).unwrap_or("");
                lines.push(format!("[{}] {role} \"{name}\"", path.join(",")));
            }
            Ok(lines.join("\n"))
        }
        "menu_click" => {
            let titles = args
                .get("path_titles")
                .and_then(Value::as_array)
                .ok_or_else(|| err("ui menu_click: path_titles (массив названий) обязателен"))?;
            let titles_json = serde_json::to_string(titles).map_err(|error| err(error.to_string()))?;
            let mut cli = vec![
                "menu_click".to_string(),
                "--path-titles".into(),
                titles_json,
            ];
            cli.extend(app_selector(args));
            let payload = atspi_json(&cli, 6_000)?;
            let clicked = payload.get("clicked").and_then(Value::as_str).unwrap_or("");
            Ok(format!("Пункт меню нажат: «{clicked}»"))
        }
        "screenshot" => screenshot_impl(args),
        "zoom" => {
            let x = arg_i64(args, "x").ok_or_else(|| err("ui zoom: x обязателен"))?;
            let y = arg_i64(args, "y").ok_or_else(|| err("ui zoom: y обязателен"))?;
            let (w, h) = match (arg_i64(args, "w"), arg_i64(args, "h")) {
                (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
                _ => {
                    let radius = arg_i64(args, "radius").unwrap_or(120).max(1);
                    (radius * 2, radius * 2)
                }
            };
            let left = x - w / 2;
            let top = y - h / 2;
            let mut shot_args = json!({
                "clip": {"x": left, "y": top, "width": w, "height": h}
            });
            if let Some(window_id) = args.get("window_id") {
                shot_args["window_id"] = window_id.clone();
            }
            let path = screenshot_impl(&shot_args)?;
            let path_buf = PathBuf::from(&path);
            if let Ok(mut image) = image::open(&path_buf) {
                let width = (image.width() * 2).max(1);
                let height = (image.height() * 2).max(1);
                image = image.resize_exact(
                    width,
                    height,
                    image::imageops::FilterType::Lanczos3,
                );
                let _ = image.save(&path_buf);
            }
            Ok(format!("zoom: {path} (область {w}x{h} в ({left}, {top}), увеличено ×2)"))
        }
        "highlight" => {
            let x = arg_i64(args, "x").ok_or_else(|| err("ui highlight: x обязателен"))?;
            let y = arg_i64(args, "y").ok_or_else(|| err("ui highlight: y обязателен"))?;
            let w = arg_i64(args, "w").ok_or_else(|| err("ui highlight: w обязателен"))?;
            let h = arg_i64(args, "h").ok_or_else(|| err("ui highlight: h обязателен"))?;
            Ok(format!(
                "highlight: прямоугольник x={x} y={y} w={w} h={h} (оверлей под Cinnamon Wayland не рисуется; используй ui zoom или screenshot clip)"
            ))
        }
        other => fail(format!(
            "ui: неизвестное действие {other}; доступно: tree, find, click, set_value, focus, menu_list, menu_click, screenshot, zoom, highlight"
        )),
    }
}

// ---------------------------------------------------------------------------
// Mouse / keyboard (ydotool on Wayland, xdotool on X11)
// ---------------------------------------------------------------------------

fn ydotoold_socket() -> Option<PathBuf> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let path = PathBuf::from(runtime).join(".ydotool_socket");
    if path.exists() { Some(path) } else { None }
}

fn ydotool_run(args: &[&str], timeout_ms: u64) -> PlatformResult<String> {
    require_tool("ydotool", "sudo apt install ydotool")?;
    let socket = ydotoold_socket().or_else(|| {
        std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .map(|dir| PathBuf::from(dir).join(".ydotool_socket"))
    });
    let socket_string = socket.map(|p| p.to_string_lossy().into_owned());
    let envs: Vec<(&str, &str)> = socket_string
        .as_deref()
        .map(|path| vec![("YDOTOOL_SOCKET", path)])
        .unwrap_or_default();
    let out = run_command_env("ydotool", args, &envs, timeout_ms)?;
    if out.ok {
        Ok(out.stdout)
    } else {
        let stderr = if out.stderr.trim().is_empty() { out.stdout } else { out.stderr };
        if stderr.to_lowercase().contains("socket") || stderr.to_lowercase().contains("connect") {
            fail(format!(
                "ydotool не подключился к ydotoold: {}. Запусти: systemctl --user enable --now ydotoold",
                truncate_chars(stderr.trim(), 300)
            ))
        } else {
            fail(format!("ydotool: {}", truncate_chars(stderr.trim(), 300)))
        }
    }
}

fn xdotool_run(args: &[&str], timeout_ms: u64) -> PlatformResult<String> {
    require_tool("xdotool", "sudo apt install xdotool")?;
    run_ok("xdotool", args, timeout_ms)
}

fn pointer_helper_path() -> PlatformResult<PathBuf> {
    embedded_helper_path("uinput_pointer.py", include_str!("linux/uinput_pointer.py"))
}

/// Inject absolute pointer events through a temporary /dev/uinput EV_ABS device.
/// Coordinates are logical screen pixels (same space as DisplayConfig); the helper
/// maps them linearly onto the compositor's logical desktop bounding box, so
/// multi-monitor scales and pointer acceleration do not distort the target.
fn pointer_inject(command: &[&str]) -> PlatformResult<()> {
    let state = get_display_state()?;
    let (min_x, min_y, width, height) = logical_bbox(&state);
    let script = pointer_helper_path()?;
    let min_x_s = format!("{min_x}");
    let min_y_s = format!("{min_y}");
    let width_s = format!("{width}");
    let height_s = format!("{height}");
    let script_s = script.to_string_lossy().into_owned();
    let mut owned: Vec<String> = vec![
        script_s.clone(),
        min_x_s,
        min_y_s,
        width_s,
        height_s,
    ];
    owned.extend(command.iter().map(|item| item.to_string()));
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let out = run_command("python3", &refs, DEFAULT_TIMEOUT_MS)?;
    if !out.ok {
        let message = if out.stderr.trim().is_empty() { out.stdout } else { out.stderr };
        return fail(truncate_chars(message.trim(), 400));
    }
    Ok(())
}

/// Wayland mouse: absolute moves/clicks/drags go through an EV_ABS uinput
/// device (exact logical pixels, no pointer acceleration), while wheel scrolling
/// and keyboard use ydotoold/ydotool (EV_REL wheel + keycodes are exact).
fn mouse_impl(action: &str, args: &Value) -> PlatformResult<String> {
    active_app_check(args)?;
    let action = action.to_lowercase();
    let wayland = session_is_wayland() || which("xdotool").is_none();
    if wayland {
        match action.as_str() {
            "move" => {
                let x = arg_i64(args, "x").ok_or_else(|| err("mouse move: x обязателен"))?;
                let y = arg_i64(args, "y").ok_or_else(|| err("mouse move: y обязателен"))?;
                pointer_inject(&["move", &x.to_string(), &y.to_string()])?;
                Ok(format!("Курсор перемещён в ({x}, {y})."))
            }
            "click" | "double_click" | "right_click" => {
                let x = arg_i64(args, "x");
                let y = arg_i64(args, "y");
                if let (Some(x), Some(y)) = (x, y) {
                    let action_name = if action == "double_click" {
                        "double_click"
                    } else if action == "right_click" {
                        "click"
                    } else {
                        "click"
                    };
                    let side = if action == "right_click" { Some("right") } else { None };
                    let mut command: Vec<String> = vec![action_name.into(), x.to_string(), y.to_string()];
                    if let Some(side) = side {
                        command.push(side.into());
                    }
                    let refs: Vec<&str> = command.iter().map(String::as_str).collect();
                    pointer_inject(&refs)?;
                } else {
                    // No coordinates: click at the current pointer position via ydotool.
                    let button = if action == "right_click" { "0xC1" } else { "0xC0" };
                    let repeats = if action == "double_click" { 2 } else { 1 };
                    for index in 0..repeats {
                        ydotool_run(&["click", button], DEFAULT_TIMEOUT_MS)?;
                        if index + 1 < repeats {
                            std::thread::sleep(Duration::from_millis(80));
                        }
                    }
                }
                let label = if action == "double_click" { "Двойной клик" } else if action == "right_click" { "Правый клик" } else { "Клик" };
                Ok(format!("{label} выполнен."))
            }
            "drag" => {
                let x = arg_i64(args, "x").ok_or_else(|| err("mouse drag: x обязателен"))?;
                let y = arg_i64(args, "y").ok_or_else(|| err("mouse drag: y обязателен"))?;
                let to_x = arg_i64(args, "to_x").ok_or_else(|| err("mouse drag: to_x обязателен"))?;
                let to_y = arg_i64(args, "to_y").ok_or_else(|| err("mouse drag: to_y обязателен"))?;
                pointer_inject(&[
                    "drag",
                    &x.to_string(),
                    &y.to_string(),
                    &to_x.to_string(),
                    &to_y.to_string(),
                ])?;
                Ok(format!("Перетащил ({x}, {y}) → ({to_x}, {to_y})."))
            }
            "scroll" => {
                let dx = arg_i64(args, "dx").unwrap_or(0);
                let dy = arg_i64(args, "dy").unwrap_or(0);
                if dx == 0 && dy == 0 {
                    return fail("mouse scroll: нужен ненулевой dx или dy");
                }
                // ydotool wheel: x = horizontal (hi-res wheel), y = vertical notches
                ydotool_run(
                    &["mousemove", "-w", "--", &dx.to_string(), &dy.to_string()],
                    DEFAULT_TIMEOUT_MS,
                )?;
                Ok(format!("Прокрутка ({dx}, {dy})."))
            }
            other => fail(format!(
                "mouse: неизвестное действие {other}; доступно: move, click, double_click, right_click, drag, scroll"
            )),
        }
    } else {
        match action.as_str() {
            "move" => {
                let x = arg_i64(args, "x").ok_or_else(|| err("mouse move: x обязателен"))?;
                let y = arg_i64(args, "y").ok_or_else(|| err("mouse move: y обязателен"))?;
                xdotool_run(&["mousemove", &x.to_string(), &y.to_string()], DEFAULT_TIMEOUT_MS)?;
                Ok(format!("Курсор перемещён в ({x}, {y})."))
            }
            "click" | "double_click" | "right_click" => {
                let x = arg_i64(args, "x");
                let y = arg_i64(args, "y");
                if let (Some(x), Some(y)) = (x, y) {
                    xdotool_run(&["mousemove", &x.to_string(), &y.to_string()], DEFAULT_TIMEOUT_MS)?;
                }
                let button = if action == "right_click" { "3" } else { "1" };
                let repeats = if action == "double_click" { "2" } else { "1" };
                xdotool_run(&["click", "--repeat", repeats, "--delay", "80", button], DEFAULT_TIMEOUT_MS)?;
                Ok(format!("Клик выполнен (xdotool, кнопка {button})."))
            }
            "drag" => {
                let x = arg_i64(args, "x").ok_or_else(|| err("mouse drag: x обязателен"))?;
                let y = arg_i64(args, "y").ok_or_else(|| err("mouse drag: y обязателен"))?;
                let to_x = arg_i64(args, "to_x").ok_or_else(|| err("mouse drag: to_x обязателен"))?;
                let to_y = arg_i64(args, "to_y").ok_or_else(|| err("mouse drag: to_y обязателен"))?;
                xdotool_run(&["mousemove", &x.to_string(), &y.to_string()], DEFAULT_TIMEOUT_MS)?;
                xdotool_run(&["mousedown", "1"], DEFAULT_TIMEOUT_MS)?;
                xdotool_run(&["mousemove", &to_x.to_string(), &to_y.to_string()], DEFAULT_TIMEOUT_MS)?;
                xdotool_run(&["mouseup", "1"], DEFAULT_TIMEOUT_MS)?;
                Ok(format!("Перетащил ({x}, {y}) → ({to_x}, {to_y})."))
            }
            "scroll" => {
                let dx = arg_i64(args, "dx").unwrap_or(0);
                let dy = arg_i64(args, "dy").unwrap_or(0);
                // 15 pixels per wheel notch
                if dy != 0 {
                    let button = if dy > 0 { "4" } else { "5" };
                    let clicks = (dy.abs() / 15).max(1);
                    xdotool_run(&["click", "--repeat", &clicks.to_string(), button], DEFAULT_TIMEOUT_MS)?;
                }
                if dx != 0 {
                    let button = if dx > 0 { "7" } else { "6" };
                    let clicks = (dx.abs() / 15).max(1);
                    xdotool_run(&["click", "--repeat", &clicks.to_string(), button], DEFAULT_TIMEOUT_MS)?;
                }
                Ok(format!("Прокрутка ({dx}, {dy})."))
            }
            other => fail(format!("mouse: неизвестное действие {other}")),
        }
    }
}

fn key_code_for_name(name: &str) -> Option<u32> {
    let lower = name.to_lowercase();
    let code = match lower.as_str() {
        "escape" | "esc" => 1,
        "1" | "!" => 2,
        "2" | "@" => 3,
        "3" | "#" => 4,
        "4" | "$" => 5,
        "5" | "%" => 6,
        "6" | "^" => 7,
        "7" | "&" => 8,
        "8" | "*" => 9,
        "9" | "(" => 10,
        "0" | ")" => 11,
        "minus" | "-" => 12,
        "equal" | "=" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" => 16,
        "w" => 17,
        "e" => 18,
        "r" => 19,
        "t" => 20,
        "y" => 21,
        "u" => 22,
        "i" => 23,
        "o" => 24,
        "p" => 25,
        "[" | "bracketleft" => 26,
        "]" | "bracketright" => 27,
        "return" | "enter" => 28,
        "ctrl" | "control" | "leftctrl" => 29,
        "a" => 30,
        "s" => 31,
        "d" => 32,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        ";" | "semicolon" => 39,
        "'" | "apostrophe" => 40,
        "`" | "grave" => 41,
        "shift" | "leftshift" => 42,
        "\\" | "backslash" => 43,
        "z" => 44,
        "x" => 45,
        "c" => 46,
        "v" => 47,
        "b" => 48,
        "n" => 49,
        "m" => 50,
        "," | "comma" => 51,
        "." | "period" => 52,
        "/" | "slash" => 53,
        "alt" | "option" | "leftalt" => 56,
        "space" => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "home" => 102,
        "up" | "arrowup" => 103,
        "pageup" => 104,
        "left" | "arrowleft" => 105,
        "right" | "arrowright" => 106,
        "end" => 107,
        "down" | "arrowdown" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "print" | "printscreen" => 99,
        "super" | "meta" | "win" | "cmd" | "command" => 125,
        _ => return None,
    };
    Some(code)
}

fn keyboard_send_key(code: u32) -> PlatformResult<()> {
    let down = format!("{code}:1");
    let up = format!("{code}:0");
    ydotool_run(&["key", &down, &up], DEFAULT_TIMEOUT_MS)?;
    Ok(())
}

fn keyboard_combo(combo: &str) -> PlatformResult<String> {
    let parts: Vec<&str> = combo.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return fail("keyboard combo: пустая комбинация");
    }
    let mut codes = Vec::new();
    for part in &parts {
        let lowered = part.to_lowercase();
        let code = match lowered.as_str() {
            "cmd" | "command" | "super" | "meta" | "win" => 125,
            "ctrl" | "control" => 29,
            "shift" => 42,
            "alt" | "option" => 56,
            other => key_code_for_name(other)
                .ok_or_else(|| err(format!("keyboard combo: неизвестная клавиша «{part}»")))?,
        };
        codes.push(code);
    }
    let mut args: Vec<String> = Vec::new();
    for code in &codes {
        args.push(format!("{code}:1"));
    }
    for code in codes.iter().rev() {
        args.push(format!("{code}:0"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut full = vec!["key"];
    full.extend(refs);
    ydotool_run(&full, DEFAULT_TIMEOUT_MS)?;
    Ok(format!("Отправлено {combo}."))
}

fn clipboard_paste_text(text: &str) -> PlatformResult<()> {
    clipboard_impl("write", Some(text))?;
    ydotool_run(&["key", "29:1", "47:1", "47:0", "29:0"], DEFAULT_TIMEOUT_MS)?;
    Ok(())
}

fn keyboard_impl(action: &str, args: &Value) -> PlatformResult<String> {
    active_app_check(args)?;
    let action = action.to_lowercase();
    let wayland = session_is_wayland() || which("xdotool").is_none();
    if !wayland {
        return match action.as_str() {
            "type" => {
                let text = arg_str(args, "text").ok_or_else(|| err("keyboard type: text обязателен"))?;
                xdotool_run(&["type", "--delay", "12", "--", text], 8_000)?;
                Ok(format!("Набрано {} символов.", text.chars().count()))
            }
            "key" => {
                let key = arg_str(args, "key").ok_or_else(|| err("keyboard key: key обязателен"))?;
                let lower_key = key.to_lowercase();
                let mapped = match lower_key.as_str() {
                    "return" | "enter" => "Return",
                    "escape" | "esc" => "Escape",
                    "tab" => "Tab",
                    "up" | "arrowup" => "Up",
                    "down" | "arrowdown" => "Down",
                    "left" | "arrowleft" => "Left",
                    "right" | "arrowright" => "Right",
                    "backspace" => "BackSpace",
                    "delete" => "Delete",
                    "home" => "Home",
                    "end" => "End",
                    "pageup" => "Prior",
                    "pagedown" => "Next",
                    other => other,
                };
                xdotool_run(&["key", mapped], DEFAULT_TIMEOUT_MS)?;
                Ok(format!("Нажата {key}."))
            }
            "combo" => {
                let combo = arg_str(args, "combo").ok_or_else(|| err("keyboard combo: combo обязателен"))?;
                let normalized = combo
                    .split('+')
                    .map(|part| match part.trim().to_lowercase().as_str() {
                        "cmd" | "command" | "super" | "meta" | "win" => "super".to_string(),
                        "ctrl" | "control" => "ctrl".to_string(),
                        "alt" | "option" => "alt".to_string(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("+");
                xdotool_run(&["key", &normalized], DEFAULT_TIMEOUT_MS)?;
                Ok(format!("Отправлено {combo}."))
            }
            other => fail(format!("keyboard: неизвестное действие {other}; доступно: type, key, combo")),
        };
    }
    match action.as_str() {
        "type" => {
            let text = arg_str(args, "text").ok_or_else(|| err("keyboard type: text обязателен"))?;
            let ascii_simple = text.chars().all(|c| c.is_ascii() && c != '\n' && c != '\r' && c != '\t');
            if ascii_simple {
                ydotool_run(&["type", "--", text], 8_000)?;
                Ok(format!("Набрано {} символов.", text.chars().count()))
            } else {
                // Plan B: ydotool type is keymap-dependent and cannot type Cyrillic/Unicode
                // reliably; put the text into the clipboard and send Ctrl+V instead.
                clipboard_paste_text(text)?;
                Ok(format!(
                    "Набрано {} символов (через буфер обмена и Ctrl+V: ydotool type не печатает не-ASCII/многострочный текст).",
                    text.chars().count()
                ))
            }
        }
        "key" => {
            let key = arg_str(args, "key").ok_or_else(|| err("keyboard key: key обязателен"))?;
            let code = key_code_for_name(key)
                .ok_or_else(|| err(format!("Неизвестная клавиша «{key}». Примеры: return, tab, escape, left, f5")))?;
            keyboard_send_key(code)?;
            Ok(format!("Нажата {key}."))
        }
        "combo" => {
            let combo = arg_str(args, "combo").ok_or_else(|| err("keyboard combo: combo обязателен"))?;
            keyboard_combo(combo)
        }
        other => fail(format!("keyboard: неизвестное действие {other}; доступно: type, key, combo")),
    }
}

// ---------------------------------------------------------------------------
// Notify
// ---------------------------------------------------------------------------

fn notify_send(title: &str, message: &str) -> PlatformResult<String> {
    require_tool("notify-send", "sudo apt install libnotify-bin")?;
    let title: String = title.chars().take(500).collect();
    let body: String = message.chars().take(500).collect();
    let mut args = vec!["-a", "HARNESS-S", "-u", "normal", "--", &title];
    if !body.is_empty() {
        args.push(&body);
    }
    run_ok("notify-send", &args, DEFAULT_TIMEOUT_MS)?;
    Ok("Уведомление отправлено.".into())
}

fn notify_action(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "send" | "" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("HARNESS-S");
            let body = args.get("body").and_then(Value::as_str).unwrap_or("");
            notify_send(title, body)
        }
        "read" | "dismiss" | "clear" => fail(
            "на Linux центр уведомлений не отдаёт историю через D-Bus (D-Bus API истории уведомлений нет; xapp-sn-watcher — только всплывающие уведомления). Действие не выполнено.",
        ),
        other => fail(format!(
            "notify: неизвестное действие {other}; доступно: send, read, dismiss, clear"
        )),
    }
}

// ---------------------------------------------------------------------------
// File index (plocate)
// ---------------------------------------------------------------------------

fn file_type_label(path: &Path) -> String {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return "нет доступа".into();
    };
    if meta.is_dir() {
        return "dir".into();
    }
    if meta.file_type().is_symlink() {
        return "symlink".into();
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => "image",
        "pdf" => "PDF",
        "md" | "txt" | "rst" | "log" => "text",
        "rs" | "py" | "js" | "ts" | "swift" | "c" | "h" | "cpp" | "go" | "java" | "sh" => "code",
        "mp3" | "flac" | "ogg" | "wav" => "audio",
        "mp4" | "mkv" | "webm" | "avi" => "video",
        "zip" | "tar" | "gz" | "xz" | "7z" | "deb" => "archive",
        _ => "file",
    }
    .into()
}

fn format_date(modified: Option<SystemTime>) -> String {
    let Some(time) = modified else {
        return "неизвестно".into();
    };
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Format as UTC date-time without external crates: use `date -d @...`.
    if let Ok(out) = run_command("date", &["-d", &format!("@{seconds}"), "+%Y-%m-%d %H:%M"], 1_000) {
        if out.ok && !out.stdout.trim().is_empty() {
            return out.stdout.trim().to_string();
        }
    }
    format!("@{seconds}")
}

/// Public for tests: run plocate (real or a test fixture script) and filter results by scope.
pub fn search_index_with(
    query: &str,
    scope: &str,
    limit: usize,
    plocate_program: &Path,
    home: &Path,
) -> PlatformResult<String> {
    let query = query.trim();
    if query.is_empty() {
        return fail("spotlight: query обязателен");
    }
    let scope_raw = scope.trim();
    let scope_normalized = if scope_raw.is_empty() { "home" } else { scope_raw };
    if scope_normalized == "network" {
        return fail(
            "spotlight scope=network: на Linux нет сетевого индекса (plocate индексирует только локальные файлы)",
        );
    }
    let limit = limit.clamp(1, 500);
    let fetch_limit = (limit.saturating_mul(10)).clamp(limit, 2_000);
    let fetch_s = fetch_limit.to_string();
    let program_s = plocate_program.to_string_lossy().into_owned();
    let out = run_command(
        &program_s,
        &["-b", "-n", &fetch_s, query],
        DEFAULT_TIMEOUT_MS.max(3_000),
    )?;
    if !out.ok {
        // plocate exits 1 with no output when nothing matched; that is not an error.
        let no_matches = out.code == Some(1) && out.stdout.trim().is_empty() && out.stderr.trim().is_empty();
        if !no_matches {
            let detail = if out.stderr.trim().is_empty() { out.stdout } else { out.stderr };
            return fail(format!(
                "plocate завершился с ошибкой: {}",
                truncate_chars(detail.trim(), 400)
            ));
        }
    }
    let home_string = home.to_string_lossy().trim_end_matches('/').to_string();
    let scope_abs = if scope_normalized.starts_with('/') {
        Some(scope_normalized.trim_end_matches('/').to_string())
    } else {
        None
    };
    let matches_scope = |result: &str| -> bool {
        match scope_normalized {
            "home" => result == home_string || result.starts_with(&format!("{home_string}/")),
            "computer" => true,
            _ => {
                if let Some(prefix) = &scope_abs {
                    result == prefix.as_str()
                        || result.starts_with(&format!("{prefix}/"))
                        || prefix.is_empty()
                } else {
                    // unknown scope: treat like absolute path if it starts with /, otherwise home
                    result == home_string || result.starts_with(&format!("{home_string}/"))
                }
            }
        }
    };
    let mut lines = Vec::new();
    for raw_line in out.stdout.lines() {
        let path_str = raw_line.trim_end();
        if path_str.is_empty() || !matches_scope(path_str) {
            continue;
        }
        let path = Path::new(path_str);
        let meta = fs::symlink_metadata(path).ok();
        let size = meta
            .as_ref()
            .map(|m| m.len().to_string())
            .unwrap_or_else(|| "?".into());
        let date = format_date(meta.as_ref().and_then(|m| m.modified().ok()));
        let kind = file_type_label(path);
        lines.push(format!("{path_str}\tразмер={size}\tдата={date}\tтип={kind}"));
        if lines.len() >= limit {
            break;
        }
    }
    if lines.is_empty() {
        return Ok(match scope_normalized {
            "home" => format!(
                "Ничего не найдено (scope=home, home={home_string}). Если индекс не покрывает /home — проверь /etc/updatedb.conf PRUNEPATHS."
            ),
            "computer" => "Ничего не найдено (scope=computer).".into(),
            other => format!("Ничего не найдено (scope={other})."),
        });
    }
    Ok(format!(
        "Найдено: {}\n{}",
        lines.len(),
        lines.join("\n")
    ))
}

fn file_index_search_impl(query: &str, limit: usize, scope: &str) -> PlatformResult<String> {
    let plocate = which("plocate")
        .or_else(|| which("locate"))
        .ok_or_else(|| err("plocate не установлен: sudo apt install plocate"))?;
    let home = home_dir().ok_or_else(|| err("HOME не задан"))?;
    search_index_with(query, scope, limit, &plocate, &home)
}

// ---------------------------------------------------------------------------
// Autostart / systemd / shortcuts
// ---------------------------------------------------------------------------

fn autostart_file() -> PlatformResult<PathBuf> {
    let home = home_dir().ok_or_else(|| err("HOME не задан"))?;
    Ok(home.join(".config/autostart/harness.desktop"))
}

fn autostart_content() -> &'static str {
    "[Desktop Entry]\nType=Application\nName=HARNESS-S\nExec=/usr/bin/harness-tauri --hidden\nTerminal=false\nX-GNOME-Autostart-enabled=true\nX-GNOME-Autostart-Delay=8\nStartupNotify=false\n"
}

fn parse_on_off(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_lowercase().as_str() {
            "on" | "true" | "1" | "enable" | "вкл" => Some(true),
            "off" | "false" | "0" | "disable" | "выкл" => Some(false),
            _ => None,
        },
        Value::Number(number) => Some(number.as_i64().unwrap_or(0) != 0),
        _ => None,
    }
}

fn autostart_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "login_item" => {
            let path = autostart_file()?;
            let value = args
                .get("value")
                .ok_or_else(|| err("launchd login_item: value (on/off) обязателен"))?;
            let on = parse_on_off(value)
                .ok_or_else(|| err("launchd login_item: value должен быть on/off"))?;
            if on {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| err(format!("не создана папка {}: {error}", parent.display())))?;
                }
                fs::write(&path, autostart_content())
                    .map_err(|error| err(format!("не записан {}: {error}", path.display())))?;
                if which("desktop-file-validate").is_some() {
                    let out = run_command("desktop-file-validate", &[path.to_string_lossy().as_ref()], DEFAULT_TIMEOUT_MS)?;
                    if !out.ok {
                        return fail(format!(
                            "desktop-file-validate: {}",
                            truncate_chars(out.detail(), 300)
                        ));
                    }
                }
                Ok(format!(
                    "Автозапуск включён: {} (Exec=/usr/bin/harness-tauri --hidden, задержка 8 с)",
                    path.display()
                ))
            } else if path.exists() {
                fs::remove_file(&path)
                    .map_err(|error| err(format!("не удалён {}: {error}", path.display())))?;
                Ok(format!("Автозапуск выключен: {} удалён.", path.display()))
            } else {
                Ok(format!("Автозапуск уже выключен ({} нет).", path.display()))
            }
        }
        "agents" => {
            let filter = arg_str(args, "filter").map(str::to_lowercase);
            let limit = arg_u64(args, "limit").unwrap_or(60).clamp(1, 500) as usize;
            let mut lines = Vec::new();
            if which("systemctl").is_some() {
                if let Ok(out) = run_command(
                    "systemctl",
                    &["--user", "list-units", "--type=service", "--no-pager", "--plain", "--no-legend"],
                    DEFAULT_TIMEOUT_MS,
                ) {
                    for line in out.stdout.lines() {
                        if !line.trim().is_empty() {
                            lines.push(format!("[systemd --user] {}", line.trim()));
                        }
                    }
                }
            }
            if let Some(home) = home_dir() {
                let autostart_dir = home.join(".config/autostart");
                if let Ok(entries) = fs::read_dir(&autostart_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                            continue;
                        }
                        lines.push(format!("[autostart] {}", path.display()));
                    }
                }
                let user_units = home.join(".config/systemd/user");
                if let Ok(entries) = fs::read_dir(&user_units) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("service") {
                            continue;
                        }
                        lines.push(format!("[user unit] {}", path.display()));
                    }
                }
            }
            lines.sort();
            lines.dedup();
            if let Some(needle) = filter {
                lines.retain(|line| line.to_lowercase().contains(&needle));
            }
            if lines.is_empty() {
                return Ok("Автозапусков и пользовательских сервисов не найдено.".into());
            }
            let total = lines.len();
            let shown: Vec<String> = lines.into_iter().take(limit).collect();
            let mut text = shown.join("\n");
            if total > limit {
                text.push_str(&format!("\n…[показано {limit} из {total}]"));
            }
            Ok(text)
        }
        other => fail(format!(
            "launchd: неизвестное действие {other}; доступно: login_item, agents"
        )),
    }
}

#[derive(Clone)]
struct DesktopEntry {
    id: String,
    name: String,
    exec: String,
    path: PathBuf,
}

fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/usr/share/applications")];
    if let Some(home) = home_dir() {
        dirs.insert(0, home.join(".local/share/applications"));
    }
    dirs
}

fn desktop_entries() -> Vec<DesktopEntry> {
    let mut entries = Vec::new();
    for dir in desktop_dirs() {
        let Ok(read) = fs::read_dir(&dir) else { continue };
        for item in read.flatten() {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else { continue };
            let mut name = String::new();
            let mut exec = String::new();
            let mut skip = false;
            for line in text.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("Name=") {
                    if name.is_empty() {
                        name = rest.to_string();
                    }
                } else if let Some(rest) = line.strip_prefix("Exec=") {
                    exec = rest.to_string();
                } else if line == "NoDisplay=true" || line == "Hidden=true" {
                    skip = true;
                }
            }
            if skip || name.is_empty() {
                continue;
            }
            let id = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            entries.push(DesktopEntry { id, name, exec, path });
        }
    }
    entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    entries
}

fn find_desktop_entry(name: &str) -> Option<DesktopEntry> {
    let needle = name.trim().to_lowercase();
    let entries = desktop_entries();
    entries
        .iter()
        .find(|e| e.id.to_lowercase() == needle || e.name.to_lowercase() == needle)
        .cloned()
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.name.to_lowercase().contains(&needle) || e.id.to_lowercase().contains(&needle))
                .cloned()
        })
}

fn shortcut_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "list" | "" => {
            let entries = desktop_entries();
            if entries.is_empty() {
                return Ok("В меню нет приложений .desktop.".into());
            }
            let mut lines: Vec<String> = entries
                .iter()
                .map(|e| format!("{}\t{}\tExec={}", e.id, e.name, e.exec))
                .collect();
            let total = lines.len();
            lines.truncate(200);
            let mut out = format!("Приложений: {total} (из .desktop в меню)\n{}", lines.join("\n"));
            if total > 200 {
                out.push_str(&format!("\n…[показаны первые 200 из {total}]"));
            }
            Ok(out)
        }
        "run" => {
            let name = arg_str(args, "name").ok_or_else(|| err("shortcut run: name обязателен"))?;
            let entry = find_desktop_entry(name)
                .ok_or_else(|| err(format!("shortcut «{name}» не найдена среди .desktop-приложений")))?;
            require_tool("gtk-launch", "sudo apt install libgtk-3-bin")?;
            spawn_detached("gtk-launch", &[&entry.id])?;
            Ok(format!("Запущено: {} ({})", entry.name, entry.id))
        }
        "view" => {
            let name = arg_str(args, "name").ok_or_else(|| err("shortcut view: name обязателен"))?;
            let entry = find_desktop_entry(name)
                .ok_or_else(|| err(format!("shortcut «{name}» не найдена среди .desktop-приложений")))?;
            let text = fs::read_to_string(&entry.path)
                .map_err(|error| err(format!("не прочитан {}: {error}", entry.path.display())))?;
            Ok(format!("{}\n\n{}", entry.path.display(), truncate_chars(&text, 4_000)))
        }
        other => fail(format!("shortcut: неизвестное действие {other}; доступно: list, run, view")),
    }
}

fn script_impl(lang: &str, source: &str) -> PlatformResult<String> {
    let lang = lang.trim().to_lowercase();
    match lang.as_str() {
        "sh" | "bash" | "shell" => {
            let source = source.trim();
            if source.is_empty() {
                return fail("script: source пуст");
            }
            require_tool("bash", "sudo apt install bash")?;
            let out = run_command("bash", &["-lc", source], 10_000)?;
            let mut text = if out.stdout.is_empty() {
                out.stderr.clone()
            } else if out.stderr.trim().is_empty() {
                out.stdout.clone()
            } else {
                format!("{}\n[stderr]\n{}", out.stdout, out.stderr)
            };
            if text.trim().is_empty() {
                text = if out.ok {
                    "(вывод пуст)".into()
                } else {
                    format!("(код выхода {})", out.code.unwrap_or(-1))
                };
            }
            let mut text = truncate_chars(text.trim(), 20_000);
            if !out.ok {
                text = format!("Скрипт завершился с ошибкой{}:\n{text}", out.code.map(|c| format!(" (код {c})")).unwrap_or_default());
            }
            Ok(text)
        }
        "applescript" | "jxa" | "javascript" | "osascript" => fail(
            "AppleScript/JXA на Linux нет; передай language: sh. Для .desktop-приложений используй shortcut.",
        ),
        other => fail(format!(
            "script: язык «{other}» не поддерживается на Linux; доступно: sh (bash)"
        )),
    }
}

// ---------------------------------------------------------------------------
// Power / audio
// ---------------------------------------------------------------------------

fn battery_status() -> Option<String> {
    let mut parts = Vec::new();
    if let Ok(out) = run_command("upower", &["-d"], 2_000) {
        if out.ok {
            let mut current_device = String::new();
            let mut state = String::new();
            let mut percentage = String::new();
            let mut rate = String::new();
            let mut time_to = String::new();
            for line in out.stdout.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("Device:") {
                    if !state.is_empty() || !percentage.is_empty() {
                        break;
                    }
                    current_device = trimmed.to_string();
                } else if let Some(rest) = trimmed.strip_prefix("state:") {
                    if current_device.contains("battery") || state.is_empty() {
                        state = rest.trim().to_string();
                    }
                } else if let Some(rest) = trimmed.strip_prefix("percentage:") {
                    percentage = rest.trim().to_string();
                } else if let Some(rest) = trimmed.strip_prefix("energy-rate:") {
                    rate = rest.trim().to_string();
                } else if let Some(rest) = trimmed.strip_prefix("time to empty:") {
                    time_to = rest.trim().to_string();
                } else if let Some(rest) = trimmed.strip_prefix("time to full:") {
                    time_to = rest.trim().to_string();
                }
            }
            if !percentage.is_empty() {
                parts.push(format!(
                    "батарея: {percentage}, состояние {}{}{}",
                    if state.is_empty() { "неизвестно" } else { &state },
                    if rate.is_empty() { String::new() } else { format!(", расход {rate}") },
                    if time_to.is_empty() { String::new() } else { format!(", до края {time_to}") },
                ));
            }
        }
    }
    if parts.is_empty() {
        if let Some(capacity) = read_trim("/sys/class/power_supply/BAT1/capacity") {
            parts.push(format!("батарея BAT1: {capacity}%"));
        }
    }
    if let Ok(out) = run_command("powerprofilesctl", &["get"], 1_500) {
        if out.ok && !out.stdout.trim().is_empty() {
            parts.push(format!("профиль питания: {}", out.stdout.trim()));
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("; ")) }
}

fn power_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "status" => {
            let mut lines = Vec::new();
            if let Some(battery) = battery_status() {
                lines.push(battery);
            } else {
                lines.push("Батарея: данных нет (upower/BAT1 недоступны).".into());
            }
            if let Some(uptime) = uptime_seconds() {
                lines.push(format!("Аптайм: {}", format_uptime(uptime)));
            }
            Ok(lines.join("\n"))
        }
        "sleep" => {
            need_confirm(args, "power sleep")?;
            require_tool("systemctl", "sudo apt install systemd")?;
            run_ok("systemctl", &["suspend"], DEFAULT_TIMEOUT_MS)?;
            Ok("Система уходит в сон.".into())
        }
        "lock" => {
            if which("cinnamon-screensaver-command").is_some() {
                run_ok("cinnamon-screensaver-command", &["-l"], DEFAULT_TIMEOUT_MS)?;
                Ok("Экран заблокирован.".into())
            } else if which("loginctl").is_some() {
                run_ok("loginctl", &["lock-session"], DEFAULT_TIMEOUT_MS)?;
                Ok("Сессия заблокирована (loginctl).".into())
            } else {
                fail("power lock: нет cinnamon-screensaver-command и loginctl")
            }
        }
        "display_off" => fail(
            "power display_off недоступен под Cinnamon Wayland: нет D-Bus метода выключения дисплея (org.cinnamon.SettingsDaemon.Power.Screen умеет только яркость), а xset dpms под Xwayland не управляет Wayland-выводами. Используй power lock или brightness 0.",
        ),
        "caffeinate" => {
            let slot = CAFFEINATE_PID.get_or_init(|| Mutex::new(None));
            let mut guard = slot.lock().unwrap();
            let value = args.get("value");
            let off = args.get("off").and_then(Value::as_bool).unwrap_or(false)
                || matches!(value, Some(Value::Bool(false)))
                || matches!(value, Some(Value::String(text)) if text.eq_ignore_ascii_case("off"));
            if off {
                if let Some(pid) = guard.take() {
                    let _ = run_command("kill", &["-TERM", &pid.to_string()], 1_000);
                    return Ok(format!("caffeinate выключен (pid {pid})."));
                }
                return Ok("caffeinate уже выключен.".into());
            }
            let seconds = arg_u64(args, "seconds").unwrap_or(300).clamp(1, 3_600);
            if let Some(pid) = guard.take() {
                let _ = run_command("kill", &["-TERM", &pid.to_string()], 1_000);
            }
            require_tool("systemd-inhibit", "sudo apt install systemd")?;
            let sleep_secs = seconds.to_string();
            let child = Command::new("systemd-inhibit")
                .args([
                    "--what=idle:sleep",
                    "--who=HARNESS-S",
                    "--why=HARNESS-S caffeinate",
                    "--mode=block",
                    "sleep",
                    &sleep_secs,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| err(format!("systemd-inhibit: {error}")))?;
            let pid = child.id();
            *guard = Some(pid);
            Ok(format!("caffeinate включён на {seconds} с (pid {pid}, systemd-inhibit idle:sleep)."))
        }
        "low_power" => {
            let value = args.get("value").or_else(|| args.get("on"));
            let on = match value {
                Some(v) => parse_on_off(v).unwrap_or(matches!(v.as_str(), Some("power-saver") | Some("saver"))),
                None => true,
            };
            if which("powerprofilesctl").is_none() {
                return fail("power low_power: powerprofilesctl недоступен (служба power-profiles-daemon не активна)");
            }
            let profile = if on { "power-saver" } else { "balanced" };
            run_ok("powerprofilesctl", &["set", profile], DEFAULT_TIMEOUT_MS)?;
            Ok(format!("Профиль питания: {profile}"))
        }
        "brightness" => {
            let value = arg_f64(args, "value")
                .ok_or_else(|| err("power brightness: value (0..100) обязателен"))?;
            if !(0.0..=100.0).contains(&value) {
                return fail("power brightness: value должен быть 0..100");
            }
            if let Some(index) = arg_u64(args, "display") {
                if let Ok(state) = get_display_state() {
                    let views = display_views(&state);
                    if let Some(view) = views.get(index as usize) {
                        if !view.builtin {
                            return fail(
                                "яркость внешних мониторов недоступна: нет ddcutil (sudo apt install ddcutil)",
                            );
                        }
                    } else {
                        return fail(format!("монитор с индексом {index} не найден"));
                    }
                }
            }
            require_tool("brightnessctl", "sudo apt install brightnessctl")?;
            let device = if let Ok(list) = run_command("brightnessctl", &["-l"], DEFAULT_TIMEOUT_MS) {
                let has_amdgpu = list.stdout.contains("amdgpu_bl2");
                if has_amdgpu { Some("amdgpu_bl2") } else { None }
            } else {
                None
            };
            let target = format!("{}%", value.round() as u32);
            let mut cli = vec!["set", &target];
            if let Some(device) = device {
                cli = vec!["-d", device, "set", &target];
            }
            run_ok("brightnessctl", &cli, DEFAULT_TIMEOUT_MS)?;
            Ok(format!("Яркость встроенного экрана: {}%", value.round() as u32))
        }
        "volume" => {
            let value = arg_f64(args, "value")
                .ok_or_else(|| err("power volume: value (0..100) обязателен"))?;
            if !(0.0..=100.0).contains(&value) {
                return fail("power volume: value должен быть 0..100");
            }
            if which("wpctl").is_none() {
                return fail("power volume: wpctl (WirePlumber) не установлен");
            }
            run_ok(
                "wpctl",
                &["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{}%", value.round() as u32)],
                DEFAULT_TIMEOUT_MS,
            )?;
            Ok(format!("Громкость вывода: {}%", value.round() as u32))
        }
        "mute" => {
            let input = args.get("input").and_then(Value::as_bool).unwrap_or(false);
            let target = if input {
                "@DEFAULT_AUDIO_SOURCE@"
            } else {
                "@DEFAULT_AUDIO_SINK@"
            };
            let arg = match args.get("value") {
                Some(Value::Bool(flag)) => if *flag { "1" } else { "0" },
                Some(Value::String(text)) => match text.trim().to_lowercase().as_str() {
                    "on" | "true" | "1" | "mute" | "вкл" => "1",
                    "off" | "false" | "0" | "unmute" | "выкл" => "0",
                    _ => return fail("power mute: value должен быть on/off"),
                },
                Some(Value::Number(number)) => if number.as_i64().unwrap_or(0) != 0 { "1" } else { "0" },
                None => "2", // toggle
                _ => return fail("power mute: value должен быть on/off"),
            };
            if which("wpctl").is_none() {
                return fail("power mute: wpctl (WirePlumber) не установлен");
            }
            run_ok("wpctl", &["set-mute", target, arg], DEFAULT_TIMEOUT_MS)?;
            let label = if input { "микрофон" } else { "вывод" };
            Ok(format!("Mute ({label}): {}", match arg { "1" => "включён", "0" => "выключен", _ => "переключён" }))
        }
        "media" => {
            if which("playerctl").is_none() {
                return fail("playerctl не установлен: sudo apt install playerctl");
            }
            let command = match args.get("value") {
                Some(Value::String(text)) => match text.trim().to_lowercase().as_str() {
                    "play" => "play",
                    "pause" => "pause",
                    "play-pause" | "toggle" => "play-pause",
                    "next" => "next",
                    "previous" | "prev" => "previous",
                    "stop" => "stop",
                    "status" => "status",
                    other => return fail(format!("power media: неизвестная команда «{other}»")),
                },
                Some(Value::Bool(flag)) => if *flag { "play" } else { "pause" },
                _ => "status",
            };
            let out = run_command("playerctl", &[command], DEFAULT_TIMEOUT_MS)?;
            if !out.ok {
                return fail(format!(
                    "playerctl {command}: {}",
                    truncate_chars(out.detail(), 300)
                ));
            }
            Ok(if out.stdout.trim().is_empty() {
                format!("playerctl {command}: нет активного плеера")
            } else {
                out.stdout.trim().to_string()
            })
        }
        "audio" => {
            let device = arg_str(args, "device");
            let id = arg_u64(args, "id");
            if which("pactl").is_some() {
                let mut lines = Vec::new();
                if let Ok(out) = run_command("pactl", &["list", "short", "sinks"], DEFAULT_TIMEOUT_MS) {
                    if out.ok {
                        for line in out.stdout.lines() {
                            lines.push(format!("sink: {line}"));
                        }
                    }
                }
                if args.get("direction").and_then(Value::as_str) != Some("output") {
                    if let Ok(out) = run_command("pactl", &["list", "short", "sources"], DEFAULT_TIMEOUT_MS) {
                        if out.ok {
                            for line in out.stdout.lines() {
                                lines.push(format!("source: {line}"));
                            }
                        }
                    }
                }
                let filtered: Vec<String> = lines
                    .into_iter()
                    .filter(|line| {
                        let lower = line.to_lowercase();
                        let device_ok = device.map(|d| lower.contains(&d.to_lowercase())).unwrap_or(true);
                        let id_ok = id.map(|i| line.split('\t').next().and_then(|v| v.trim().parse::<u64>().ok()) == Some(i)).unwrap_or(true);
                        device_ok && id_ok
                    })
                    .collect();
                if filtered.is_empty() {
                    return Ok("Аудиоустройства не найдены.".into());
                }
                return Ok(filtered.join("\n"));
            }
            if which("wpctl").is_some() {
                let out = run_ok("wpctl", &["status"], DEFAULT_TIMEOUT_MS)?;
                return Ok(truncate_chars(&out, 6_000));
            }
            fail("power audio: нет pactl и wpctl")
        }
        "restart" => {
            need_confirm(args, "power restart")?;
            require_tool("systemctl", "sudo apt install systemd")?;
            run_ok("systemctl", &["reboot"], DEFAULT_TIMEOUT_MS)?;
            Ok("Перезагрузка запущена.".into())
        }
        "shutdown" => {
            need_confirm(args, "power shutdown")?;
            require_tool("systemctl", "sudo apt install systemd")?;
            run_ok("systemctl", &["poweroff"], DEFAULT_TIMEOUT_MS)?;
            Ok("Выключение запущено.".into())
        }
        other => fail(format!(
            "power: неизвестное действие {other}; доступно: status, sleep, lock, display_off, caffeinate, low_power, brightness, volume, mute, media, audio, restart, shutdown"
        )),
    }
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

fn url_host(url: &str) -> Option<String> {
    let after_scheme = url.split_once("://")?.1;
    let authority = after_scheme.split('/').next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        return Some(host_port[1..end].to_string());
    }
    Some(host_port.split(':').next().unwrap_or(host_port).to_lowercase())
}

fn is_local_host(host: &str) -> bool {
    let host = host.trim().to_lowercase();
    if host == "localhost" || host == "::1" || host.ends_with(".local") {
        return true;
    }
    let mut parts = host.split('.');
    let first: Option<u32> = parts.next().and_then(|p| p.parse().ok());
    let second: Option<u32> = parts.next().and_then(|p| p.parse().ok());
    match (first, second) {
        (Some(127), _) => true,
        (Some(10), _) => true,
        (Some(192), Some(168)) => true,
        (Some(172), Some(second)) if (16..=31).contains(&second) => true,
        _ => false,
    }
}

fn mask_proxy_value(raw: &str) -> String {
    if let Some((scheme, rest)) = raw.split_once("://") {
        if let Some((_creds, host)) = rest.rsplit_once('@') {
            return format!("{scheme}://***@{host}");
        }
    }
    raw.to_string()
}

fn gsettings_get(schema: &str, key: &str) -> String {
    run_ok("gsettings", &["get", schema, key], 1_500)
        .unwrap_or_default()
        .trim()
        .trim_matches('\'')
        .to_string()
}

fn network_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "ports" => {
            let out = run_ok("ss", &["-tulpnH"], DEFAULT_TIMEOUT_MS)?;
            let port_filter = arg_u64(args, "port");
            let text_filter = arg_str(args, "filter").map(str::to_lowercase);
            let mut lines = Vec::new();
            for line in out.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(port) = port_filter {
                    let needle = format!(":{port}");
                    let local = trimmed.split_whitespace().nth(4).unwrap_or("");
                    let peer = trimmed.split_whitespace().nth(5).unwrap_or("");
                    if !local.ends_with(&needle) && !peer.ends_with(&needle) {
                        continue;
                    }
                }
                if let Some(filter) = &text_filter {
                    if !trimmed.to_lowercase().contains(filter) {
                        continue;
                    }
                }
                lines.push(trimmed.to_string());
            }
            if lines.is_empty() {
                return Ok("Слушателей не найдено.".into());
            }
            Ok(format!(
                "Слушателей: {}\n{}\n\nПримечание: без root видны только процессы текущего пользователя; чужие сокеты показываются без имени процесса.",
                lines.len(),
                lines.join("\n")
            ))
        }
        "interfaces" => {
            let link_out = run_ok("ip", &["-j", "link"], DEFAULT_TIMEOUT_MS)?;
            let addr_out = run_ok("ip", &["-j", "addr"], DEFAULT_TIMEOUT_MS)?;
            let links: Vec<Value> = serde_json::from_str(&link_out).unwrap_or_default();
            let addrs: Vec<Value> = serde_json::from_str(&addr_out).unwrap_or_default();
            let mut lines = Vec::new();
            for addr in &addrs {
                let name = addr.get("ifname").and_then(Value::as_str).unwrap_or("?");
                let state = addr
                    .get("operstate")
                    .and_then(Value::as_str)
                    .unwrap_or("UNKNOWN");
                let mac = addr.get("address").and_then(Value::as_str).unwrap_or("");
                let link = links.iter().find(|l| l.get("ifname").and_then(Value::as_str) == Some(name));
                let mtu = link.and_then(|l| l.get("mtu")).and_then(Value::as_i64).unwrap_or(0);
                lines.push(format!("{name}: state={state} mac={mac} mtu={mtu}"));
                for info in addr.get("addr_info").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let family = info.get("family").and_then(Value::as_str).unwrap_or("");
                    let local = info.get("local").and_then(Value::as_str).unwrap_or("");
                    let prefix = info.get("prefixlen").and_then(Value::as_i64).unwrap_or(0);
                    if local.is_empty() {
                        continue;
                    }
                    if family == "inet6" && local.starts_with("fe80") {
                        continue;
                    }
                    lines.push(format!("    {family} {local}/{prefix}"));
                }
            }
            if let Ok(route_out) = run_ok("ip", &["-j", "route"], DEFAULT_TIMEOUT_MS) {
                if let Ok(routes) = serde_json::from_str::<Vec<Value>>(&route_out) {
                    for route in routes {
                        if route.get("dst").and_then(Value::as_str) == Some("default") {
                            if let Some(gateway) = route.get("gateway").and_then(Value::as_str) {
                                lines.push(format!("шлюз по умолчанию: {gateway}"));
                                break;
                            }
                        }
                    }
                }
            }
            if lines.is_empty() {
                return fail("интерфейсы не прочитаны (ip вернул пустую таблицу)");
            }
            Ok(lines.join("\n"))
        }
        "dns" => {
            if let Some(host) = arg_str(args, "host") {
                if which("resolvectl").is_some() {
                    let out = run_command("resolvectl", &["query", host], 3_000)?;
                    if out.ok && !out.stdout.trim().is_empty() {
                        return Ok(truncate_chars(out.stdout.trim(), 3_000));
                    }
                }
                let out = run_command("getent", &["ahosts", host], 3_000)?;
                if !out.ok || out.stdout.trim().is_empty() {
                    return fail(format!("{host} не разрешается."));
                }
                return Ok(format!("{host}: {}", out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("; ")));
            }
            if which("resolvectl").is_some() {
                let out = run_command("resolvectl", &["status", "--no-pager"], 3_000)?;
                if out.ok {
                    return Ok(truncate_chars(out.stdout.trim(), 8_000));
                }
            }
            fail("dns: укажи host или установи systemd-resolved (resolvectl)")
        }
        "ping" => {
            let host = arg_str(args, "host").ok_or_else(|| err("network ping: host обязателен"))?;
            let count = arg_u64(args, "count").unwrap_or(3).clamp(1, 10);
            let timeout_ms = arg_u64(args, "timeout_ms").unwrap_or(5_000).clamp(1_000, 30_000);
            let wait_seconds = ((timeout_ms + 999) / 1000).clamp(1, 10);
            let total_timeout = (count * wait_seconds * 1000 + 2_000).min(10_000);
            let count_s = count.to_string();
            let wait_s = wait_seconds.to_string();
            let out = run_command("ping", &["-c", &count_s, "-W", &wait_s, host], total_timeout)?;
            let summary: Vec<String> = out
                .stdout
                .lines()
                .filter(|line| {
                    line.contains("packet loss") || line.contains("rtt") || line.contains("min/avg/max")
                })
                .map(|line| line.trim().to_string())
                .collect();
            if out.ok || (!summary.is_empty() && !out.stdout.contains("100% packet loss")) {
                if summary.is_empty() {
                    Ok(truncate_chars(out.stdout.trim(), 2_000))
                } else {
                    Ok(summary.join(" · "))
                }
            } else {
                fail(format!(
                    "{host} не отвечает: {}",
                    truncate_chars(
                        out.detail().trim(),
                        400
                    )
                ))
            }
        }
        "http" => {
            let url = arg_str(args, "url").ok_or_else(|| err("network http: url обязателен"))?;
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return fail("network http: нужен url вида http(s)://host/path");
            }
            require_tool("curl", "sudo apt install curl")?;
            let host = url_host(url).unwrap_or_default();
            let method = arg_str(args, "method").unwrap_or("GET").to_uppercase();
            let mut cli: Vec<String> = vec![
                "-sS".into(),
                "-o".into(),
                "/dev/null".into(),
                "-w".into(),
                "%{http_code} %{time_total}".into(),
                "-X".into(),
                method.clone(),
                "--max-time".into(),
                "15".into(),
            ];
            let local = is_local_host(&host);
            if local {
                cli.push("--noproxy".into());
                cli.push("*".into());
            } else {
                let env_has_proxy = std::env::var("HTTPS_PROXY").ok().filter(|v| !v.is_empty()).is_some()
                    || std::env::var("https_proxy").ok().filter(|v| !v.is_empty()).is_some()
                    || std::env::var("HTTP_PROXY").ok().filter(|v| !v.is_empty()).is_some()
                    || std::env::var("http_proxy").ok().filter(|v| !v.is_empty()).is_some();
                if !env_has_proxy && which("gsettings").is_some() {
                    let mode = gsettings_get("org.gnome.system.proxy", "mode");
                    if mode == "manual" {
                        let schema = if url.starts_with("https://") {
                            "org.gnome.system.proxy.https"
                        } else {
                            "org.gnome.system.proxy.http"
                        };
                        let proxy_host = gsettings_get(schema, "host");
                        let proxy_port = gsettings_get(schema, "port");
                        if !proxy_host.is_empty() && !proxy_port.is_empty() && proxy_port != "0" {
                            cli.push("--proxy".into());
                            cli.push(format!("http://{proxy_host}:{proxy_port}"));
                        }
                    }
                }
            }
            if let Some(header_value) = arg_str(args, "_secret_header_value") {
                let header_name = arg_str(args, "_secret_header_name").unwrap_or("Authorization");
                cli.push("-H".into());
                cli.push(format!("{header_name}: {header_value}"));
            }
            cli.push(url.to_string());
            let refs: Vec<&str> = cli.iter().map(String::as_str).collect();
            let out = run_command("curl", &refs, 18_000)?;
            if !out.ok {
                // Never echo the header value.
                let detail = out.detail();
                let safe = match arg_str(args, "_secret_header_value") {
                    Some(secret) => detail.replace(secret, "***"),
                    None => detail.to_string(),
                };
                return fail(format!("curl: {}", truncate_chars(safe.trim(), 400)));
            }
            Ok(format!("{} {} → {}", method, url, out.stdout.trim()))
        }
        "wifi" => {
            require_tool("nmcli", "sudo apt install network-manager")?;
            if let Some(value) = args.get("value") {
                if let Some(on) = parse_on_off(value) {
                    run_ok("nmcli", &["radio", "wifi", if on { "on" } else { "off" }], DEFAULT_TIMEOUT_MS)?;
                    return Ok(format!("Wi-Fi радио: {}", if on { "включено" } else { "выключено" }));
                }
            }
            if let Some(ssid) = arg_str(args, "ssid") {
                need_confirm(args, "network wifi connect")?;
                let password = arg_str(args, "password");
                let mut cli: Vec<String> = vec![
                    "device".into(),
                    "wifi".into(),
                    "connect".into(),
                    ssid.to_string(),
                ];
                if let Some(pw) = password {
                    cli.push("password".into());
                    cli.push(pw.to_string());
                }
                let refs: Vec<&str> = cli.iter().map(String::as_str).collect();
                let out = run_command("nmcli", &refs, 8_000)?;
                if out.ok {
                    return Ok(format!("Wi-Fi: подключено к «{ssid}»"));
                }
                let mut detail = if out.stderr.is_empty() { out.stdout } else { out.stderr };
                if let Some(pw) = password {
                    detail = detail.replace(pw, "***");
                }
                return fail(format!(
                    "nmcli не подключился к «{ssid}»: {}",
                    truncate_chars(detail.trim(), 400)
                ));
            }
            let scan_requested = args.get("scan").and_then(Value::as_bool).unwrap_or(false);
            let mut wifi_cli: Vec<&str> = vec![
                "-t", "-f", "IN-USE,SSID,SIGNAL,SECURITY", "device", "wifi", "list",
            ];
            if scan_requested {
                wifi_cli.push("--rescan");
                wifi_cli.push("yes");
            }
            let wifi_timeout = if scan_requested { 10_000 } else { DEFAULT_TIMEOUT_MS };
            let out = run_command("nmcli", &wifi_cli, wifi_timeout)?;
            if !out.ok {
                return fail(format!(
                    "nmcli wifi list: {}",
                    truncate_chars(out.detail(), 400)
                ));
            }
            let mut lines: Vec<String> = Vec::new();
            for line in out.stdout.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let fields: Vec<&str> = line.split(':').collect();
                if fields.len() >= 4 {
                    let ssid = fields[1];
                    if ssid.is_empty() {
                        continue;
                    }
                    lines.push(format!(
                        "{}ssid=\"{}\" signal={}% security={}",
                        if fields[0].trim() == "*" { "* " } else { "  " },
                        ssid,
                        fields[2].trim(),
                        fields[3].trim()
                    ));
                }
            }
            if lines.is_empty() {
                Ok("Сети Wi-Fi не найдены.".into())
            } else {
                lines.truncate(40);
                Ok(format!("Сети Wi-Fi ({}):\n{}", lines.len(), lines.join("\n")))
            }
        }
        "discover" => {
            require_tool("avahi-browse", "sudo apt install avahi-utils")?;
            let types: Vec<String> = args
                .get("types")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_else(|| vec!["ssh".into(), "http".into(), "smb".into(), "ipp".into()]);
            let services: Vec<String> = types
                .iter()
                .map(|service| {
                    if service.starts_with('_') {
                        service.clone()
                    } else {
                        format!("_{service}._tcp")
                    }
                })
                .collect();
            let mut cli: Vec<&str> = vec!["-art", "--parsable"];
            let service_refs: Vec<&str> = services.iter().map(String::as_str).collect();
            cli.extend(service_refs);
            let out = run_command("avahi-browse", &cli, 4_000)?;
            if !out.ok {
                return fail(format!(
                    "avahi-browse: {}",
                    truncate_chars(out.detail(), 300)
                ));
            }
            let mut lines = Vec::new();
            for line in out.stdout.lines() {
                if !line.starts_with('=') {
                    continue;
                }
                let fields: Vec<&str> = line.split(';').collect();
                if fields.len() >= 10 {
                    lines.push(format!(
                        "{} {} {}:{} ({})",
                        fields[3], fields[4], fields[7], fields[8], fields[2]
                    ));
                }
            }
            if lines.is_empty() {
                Ok("Устройств в сети (Avahi) не найдено.".into())
            } else {
                lines.truncate(60);
                Ok(lines.join("\n"))
            }
        }
        "vpn" => {
            let mut lines = Vec::new();
            if let Ok(out) = run_command(
                "nmcli",
                &["-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"],
                2_000,
            ) {
                if out.ok {
                    for line in out.stdout.lines() {
                        let fields: Vec<&str> = line.split(':').collect();
                        if fields.len() >= 2 && fields[1].trim().to_lowercase().contains("vpn") {
                            lines.push(format!("VPN: {} ({})", fields[0], fields[2..].join(":")));
                        }
                    }
                }
            }
            if which("wg").is_some() {
                if let Ok(out) = run_command("wg", &["show"], 2_000) {
                    if out.ok && !out.stdout.trim().is_empty() {
                        lines.push(format!("WireGuard: {}", out.stdout.lines().next().unwrap_or("интерфейс активен")));
                    }
                }
            }
            if lines.is_empty() {
                if clash_listening() {
                    lines.push("VPN нет, есть прокси-клиент Clash на 7897 (verge-mihomo).".into());
                } else {
                    lines.push("VPN-подключений нет.".into());
                }
            } else if clash_listening() {
                lines.push("Также активен прокси-клиент Clash на 7897 (verge-mihomo).".into());
            }
            if let Some(value) = args.get("value").and_then(Value::as_str) {
                if value.eq_ignore_ascii_case("restart") {
                    need_confirm(args, "network vpn restart")?;
                    return fail("network vpn restart: перезапуск VPN не настроен (нет выбранного соединения/vpn-сервиса)");
                }
            }
            Ok(lines.join("\n"))
        }
        "proxy" => {
            if let Some(value) = args.get("value") {
                if let Some(on) = parse_on_off(value) {
                    need_confirm(args, "network proxy")?;
                    run_ok(
                        "gsettings",
                        &["set", "org.gnome.system.proxy", "mode", if on { "'manual'" } else { "'none'" }],
                        DEFAULT_TIMEOUT_MS,
                    )?;
                    return Ok(format!(
                        "Системный прокси: {}",
                        if on { "включён (manual)" } else { "выключен (none)" }
                    ));
                }
            }
            let mut lines = Vec::new();
            let mode = gsettings_get("org.gnome.system.proxy", "mode");
            lines.push(format!("Системный прокси (gsettings): mode={}", if mode.is_empty() { "?" } else { &mode }));
            for (label, schema) in [
                ("http", "org.gnome.system.proxy.http"),
                ("https", "org.gnome.system.proxy.https"),
                ("socks", "org.gnome.system.proxy.socks"),
            ] {
                let host = gsettings_get(schema, "host");
                let port = gsettings_get(schema, "port");
                if !host.is_empty() {
                    lines.push(format!("  {label}: {host}:{port}"));
                }
            }
            let ignore = gsettings_get("org.gnome.system.proxy", "ignore-hosts");
            if !ignore.is_empty() {
                lines.push(format!("  ignore-hosts: {ignore}"));
            }
            let mut env_lines = Vec::new();
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
                if let Ok(value) = std::env::var(key) {
                    if !value.trim().is_empty() {
                        env_lines.push(format!("  {key}={}", mask_proxy_value(value.trim())));
                    }
                }
            }
            if !env_lines.is_empty() {
                lines.push("Переменные окружения:".into());
                lines.extend(env_lines);
            }
            lines.push(format!(
                "Clash/verge-mihomo на 7897: {}",
                if clash_listening() { "слушает (127.0.0.1:7897)" } else { "не слушает" }
            ));
            Ok(lines.join("\n"))
        }
        other => fail(format!(
            "network: неизвестное действие {other}; доступно: ports, interfaces, dns, ping, http, wifi, discover, vpn, proxy"
        )),
    }
}

// ---------------------------------------------------------------------------
// System report
// ---------------------------------------------------------------------------

fn section_info() -> String {
    let mut lines = vec![
        format!("ОС: {}", os_pretty_name()),
        format!("Ядро: {}", kernel_version()),
    ];
    if let Some(uptime) = uptime_seconds() {
        lines.push(format!("Аптайм: {}", format_uptime(uptime)));
    }
    if which("nvidia-smi").is_some() {
        match run_command(
            "nvidia-smi",
            &["--query-gpu=name,driver_version,memory.total", "--format=csv,noheader"],
            2_000,
        ) {
            Ok(out) if out.ok && !out.stdout.trim().is_empty() => {
                lines.push(format!("GPU: {}", out.stdout.trim().replace('\n', "; ")));
            }
            Ok(out) => lines.push(format!("GPU: nvidia-smi не ответил ({})", truncate_chars(out.stderr.trim(), 120))),
            Err(error) => lines.push(format!("GPU: {}", error.0)),
        }
    } else {
        lines.push("GPU: nvidia-smi не установлен".into());
    }
    lines.join("\n")
}

fn section_cpu() -> String {
    let mut model = String::new();
    let mut count = 0usize;
    if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if model.is_empty() {
                if let Some(rest) = line.strip_prefix("model name") {
                    if let Some((_, value)) = rest.split_once(':') {
                        model = value.trim().to_string();
                    }
                }
            }
            if line.starts_with("processor") {
                count += 1;
            }
        }
    }
    let load = read_trim("/proc/loadavg").unwrap_or_default();
    let mut lines = vec![
        format!("CPU: {} (потоков: {})", if model.is_empty() { "неизвестно" } else { &model }, count),
    ];
    if !load.is_empty() {
        lines.push(format!("Load average: {load}"));
    }
    if let Ok(out) = run_command("lscpu", &["-J"], 2_000) {
        if out.ok {
            if let Ok(value) = serde_json::from_str::<Value>(&out.stdout) {
                if let Some(caches) = value.get("l1d_cache").and_then(Value::as_str) {
                    lines.push(format!("L1d cache: {caches}"));
                }
            }
        }
    }
    lines.join("\n")
}

fn section_memory() -> String {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return "Память: /proc/meminfo недоступен".into();
    };
    let mut values = std::collections::BTreeMap::new();
    for line in text.lines() {
        if let Some((key, rest)) = line.split_once(':') {
            let kb = rest
                .trim()
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            values.insert(key.trim().to_string(), kb);
        }
    }
    let fmt = |kb: u64| -> String {
        if kb >= 1_048_576 {
            format!("{:.1} ГиБ", kb as f64 / 1_048_576.0)
        } else {
            format!("{:.0} МиБ", kb as f64 / 1_024.0)
        }
    };
    format!(
        "Память:\n  всего: {}\n  доступно: {}\n  swap всего: {}\n  swap свободно: {}",
        fmt(*values.get("MemTotal").unwrap_or(&0)),
        fmt(*values.get("MemAvailable").unwrap_or(&0)),
        fmt(*values.get("SwapTotal").unwrap_or(&0)),
        fmt(*values.get("SwapFree").unwrap_or(&0)),
    )
}

fn section_power() -> String {
    match battery_status() {
        Some(battery) => battery,
        None => "Батарея: данных нет (upower/BAT1 недоступны)".into(),
    }
}

fn section_load() -> String {
    let load = read_trim("/proc/loadavg").unwrap_or_else(|| "неизвестно".into());
    let uptime = uptime_seconds().map(format_uptime).unwrap_or_else(|| "неизвестно".into());
    format!("Load average: {load}\nАптайм: {uptime}")
}

fn section_disk() -> String {
    match run_command("df", &["-h", "-x", "tmpfs", "-x", "devtmpfs"], DEFAULT_TIMEOUT_MS) {
        Ok(out) if out.ok => out.stdout,
        Ok(out) => format!("df: {}", truncate_chars(out.stderr.trim(), 300)),
        Err(error) => error.0,
    }
}

fn section_volumes() -> String {
    match run_command("lsblk", &["-J", "-o", "NAME,SIZE,FSTYPE,MOUNTPOINT,TYPE"], DEFAULT_TIMEOUT_MS) {
        Ok(out) if out.ok => {
            if let Ok(value) = serde_json::from_str::<Value>(&out.stdout) {
                let mut lines = Vec::new();
                fn walk(devices: &[Value], lines: &mut Vec<String>, depth: usize) {
                    for device in devices {
                        let name = device.get("name").and_then(Value::as_str).unwrap_or("?");
                        let size = device.get("size").and_then(Value::as_str).unwrap_or("");
                        let fstype = device.get("fstype").and_then(Value::as_str).unwrap_or("");
                        let mount = device.get("mountpoint").and_then(Value::as_str).unwrap_or("");
                        let kind = device.get("type").and_then(Value::as_str).unwrap_or("");
                        lines.push(format!(
                            "{}{} {} type={} fstype={} mount={}",
                            "  ".repeat(depth),
                            name,
                            size,
                            kind,
                            if fstype.is_empty() { "-" } else { fstype },
                            if mount.is_empty() { "-" } else { mount },
                        ));
                        if let Some(children) = device.get("children").and_then(Value::as_array) {
                            walk(children, lines, depth + 1);
                        }
                    }
                }
                if let Some(devices) = value.get("blockdevices").and_then(Value::as_array) {
                    walk(devices, &mut lines, 0);
                }
                if lines.is_empty() {
                    "Тома не найдены.".into()
                } else {
                    lines.join("\n")
                }
            } else {
                "lsblk: не разобран JSON".into()
            }
        }
        Ok(out) => format!("lsblk: {}", truncate_chars(out.stderr.trim(), 300)),
        Err(error) => error.0,
    }
}

fn section_processes() -> String {
    match run_command(
        "ps",
        &["-eo", "pid,ppid,rss,%cpu,comm", "--sort=-rss", "--no-headers"],
        DEFAULT_TIMEOUT_MS,
    ) {
        Ok(out) if out.ok => {
            let lines: Vec<String> = out.stdout.lines().take(15).map(str::to_string).collect();
            format!("PID PPID RSS(КБ) %CPU COMM\n{}", lines.join("\n"))
        }
        Ok(out) => format!("ps: {}", truncate_chars(out.stderr.trim(), 300)),
        Err(error) => error.0,
    }
}

fn section_sensors() -> String {
    match run_command("sensors", &[], DEFAULT_TIMEOUT_MS) {
        Ok(out) if out.ok => truncate_chars(out.stdout.trim(), 3_000),
        Ok(out) => format!("sensors: {}", truncate_chars(out.stderr.trim(), 300)),
        Err(error) => error.0,
    }
}

fn system_report_with(args: &Value) -> PlatformResult<String> {
    if let Some(action) = args.get("action").and_then(Value::as_str) {
        match action {
            "permissions" => return Ok(permissions_summary()),
            "tcc_panels" => {
                return fail("system tcc_panels: на Linux нет TCC, панелей разрешений нет; см. permissions")
            }
            _ => {}
        }
    }
    let requested: Vec<String> = args
        .get("sections")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let all = requested.is_empty();
    let want = |name: &str| -> bool {
        if all {
            return true;
        }
        requested.iter().any(|s| s == name)
    };
    let mut blocks = Vec::new();
    if want("info") {
        blocks.push(format!("## info\n{}", section_info()));
    }
    if want("cpu") {
        blocks.push(format!("## cpu\n{}", section_cpu()));
    }
    if want("memory") {
        blocks.push(format!("## memory\n{}", section_memory()));
    }
    if want("power") {
        blocks.push(format!("## power\n{}", section_power()));
    }
    if want("load") {
        blocks.push(format!("## load\n{}", section_load()));
    }
    if want("disk") {
        blocks.push(format!("## disk\n{}", section_disk()));
    }
    if want("volumes") {
        blocks.push(format!("## volumes\n{}", section_volumes()));
    }
    if want("processes") {
        blocks.push(format!("## processes\n{}", section_processes()));
    }
    if want("sensors") || want("thermal") {
        blocks.push(format!("## sensors\n{}", section_sensors()));
    }
    if blocks.is_empty() {
        return fail(format!(
            "system: неизвестные секции: {}; доступно: info, cpu, memory, power, load, disk, volumes, processes, sensors",
            requested.join(", ")
        ));
    }
    Ok(blocks.join("\n\n"))
}

// ---------------------------------------------------------------------------
// Console apps / windows
// ---------------------------------------------------------------------------

fn apps_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "list" | "" => {
            let payload = atspi_json(&["apps".into()], 5_000)?;
            let apps = payload
                .get("apps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let filter = arg_str(args, "app").map(str::to_lowercase);
            let mut lines = Vec::new();
            for app in apps {
                let name = app.get("name").and_then(Value::as_str).unwrap_or("?");
                let pid = app.get("pid").and_then(Value::as_i64).unwrap_or(0);
                let children = app.get("children").and_then(Value::as_i64).unwrap_or(0);
                let active = app.get("active").and_then(Value::as_bool).unwrap_or(false);
                if let Some(needle) = &filter {
                    if !name.to_lowercase().contains(needle) {
                        continue;
                    }
                }
                lines.push(format!(
                    "{name} (pid {pid}, окон/детей {children}{})",
                    if active { ", активно" } else { "" }
                ));
            }
            if lines.is_empty() {
                return Ok("Приложений в AT-SPI-реестре не найдено.".into());
            }
            Ok(format!(
                "Приложений в AT-SPI: {}\n{}\nПримечание: Cinnamon Wayland не публикует список окон; показаны приложения, зарегистрированные в AT-SPI. См. windows.",
                lines.len(),
                lines.join("\n")
            ))
        }
        "open" => {
            let target = arg_str(args, "target")
                .or_else(|| arg_str(args, "path"))
                .or_else(|| arg_str(args, "app"))
                .ok_or_else(|| err("apps open: target (путь, URL или приложение) обязателен"))?;
            if target.starts_with("http://") || target.starts_with("https://") || target.starts_with('/') {
                if which("xdg-open").is_none() {
                    return fail("apps open: xdg-open не установлен (sudo apt install xdg-utils)");
                }
                let pid = spawn_detached("xdg-open", &[target])?;
                return Ok(format!("Открыто через xdg-open: {target} (pid {pid})"));
            }
            if let Some(entry) = find_desktop_entry(target) {
                require_tool("gtk-launch", "sudo apt install libgtk-3-bin")?;
                let pid = spawn_detached("gtk-launch", &[&entry.id])?;
                return Ok(format!("Запущено приложение: {} ({}) pid {pid}", entry.name, entry.id));
            }
            if which("xdg-open").is_some() {
                let pid = spawn_detached("xdg-open", &[target])?;
                return Ok(format!("Открыто через xdg-open: {target} (pid {pid})"));
            }
            fail(format!("apps open: «{target}» не найдено среди .desktop-приложений, xdg-open нет"))
        }
        "activate" | "hide" => {
            // Try wmctrl only for Xwayland windows, honestly reporting the limitation.
            if which("wmctrl").is_some() {
                let out = run_command("wmctrl", &["-l"], DEFAULT_TIMEOUT_MS)?;
                if out.ok && !out.stdout.trim().is_empty() {
                    if action.eq_ignore_ascii_case("activate") {
                        if let Some(target) = arg_str(args, "app").or_else(|| arg_str(args, "target")) {
                            run_ok("wmctrl", &["-a", target], DEFAULT_TIMEOUT_MS)?;
                            return Ok(format!("Применено к Xwayland-окну через wmctrl: {target}."));
                        }
                    }
                }
            }
            fail(format!(
                "apps {action}: на Cinnamon Wayland {} недоступно: Muffin не публикует список окон (нет foreign-toplevel); wmctrl не видит нативные Wayland-окна. Работает только в X11-сессии.",
                action
            ))
        }
        "quit" => {
            need_confirm(args, "apps quit")?;
            if let Some(pid) = arg_i64(args, "pid") {
                if pid <= 1 {
                    return fail("apps quit: некорректный pid");
                }
                run_ok("kill", &["-TERM", &pid.to_string()], DEFAULT_TIMEOUT_MS)?;
                return Ok(format!("Отправлен SIGTERM процессу {pid}."));
            }
            if let Some(name) = arg_str(args, "app") {
                let payload = atspi_json(&["apps".into()], 5_000)?;
                let needle = name.to_lowercase();
                let mut killed = Vec::new();
                for app in payload.get("apps").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let app_name = app.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
                    let pid = app.get("pid").and_then(Value::as_i64).unwrap_or(0);
                    if pid > 1 && app_name.contains(&needle) {
                        let _ = run_command("kill", &["-TERM", &pid.to_string()], DEFAULT_TIMEOUT_MS);
                        killed.push(pid.to_string());
                    }
                }
                if killed.is_empty() {
                    return fail(format!("apps quit: приложение «{name}» не найдено в AT-SPI"));
                }
                return Ok(format!("Отправлен SIGTERM: pid {}.", killed.join(", ")));
            }
            fail("apps quit: нужен pid или app (и confirm: true)")
        }
        other => fail(format!("apps: неизвестное действие {other}; доступно: list, open, activate, hide, quit")),
    }
}

fn windows_tool(action: &str, args: &Value) -> PlatformResult<String> {
    match action.to_lowercase().as_str() {
        "close" => {
            if let Some(app_name) = arg_str(args, "app") {
                need_confirm(args, "windows close")?;
                let payload = atspi_json(&["apps".into()], 5_000)?;
                let needle = app_name.to_lowercase();
                let mut killed = Vec::new();
                for app in payload.get("apps").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let name = app.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
                    let pid = app.get("pid").and_then(Value::as_i64).unwrap_or(0);
                    if pid > 1 && name.contains(&needle) {
                        let _ = run_command("kill", &["-TERM", &pid.to_string()], DEFAULT_TIMEOUT_MS);
                        killed.push(pid.to_string());
                    }
                }
                if killed.is_empty() {
                    return fail(format!("windows close: приложение «{app_name}» не найдено в AT-SPI"));
                }
                return Ok(format!("Отправлен SIGTERM приложению «{app_name}»: pid {}.", killed.join(", ")));
            }
            fail(
                "windows close: список окон под Cinnamon Wayland недоступен (Muffin не публикует окна); укажи app и confirm: true, чтобы завершить приложение по pid",
            )
        }
        "list" => fail(
            "windows list: Cinnamon Wayland не публикует список окон (Muffin не поддерживает foreign-toplevel); управление окнами недоступно (работает только в X11-сессии). Приложения смотри через apps list.",
        ),
        "apps" => apps_tool("list", args),
        "move" | "resize" | "minimize" | "to_display" | "fullscreen" | "spaces" | "move_to_space" => fail(format!(
            "windows {action}: Cinnamon Wayland не публикует список окон; управление окнами недоступно (работает только в X11-сессии)"
        )),
        "mission_control" | "stage_manager" => fail(format!(
            "windows {action}: аналогов Mission Control / Stage Manager в Cinnamon Wayland нет; есть рабочие столы Cinnamon, но управление ими через этот бэкенд недоступно"
        )),
        other => fail(format!(
            "windows: неизвестное действие {other}; доступно: list, apps, move, resize, minimize, close, fullscreen, to_display, spaces, move_to_space, mission_control, stage_manager"
        )),
    }
}

// ---------------------------------------------------------------------------
// Trait implementation
// ---------------------------------------------------------------------------

impl PlatformOps for LinuxPlatformOps {
    fn configure(&self, data_dir: &Path) {
        let _ = DATA_DIR.set(data_dir.to_path_buf());
    }

    fn name(&self) -> &'static str {
        "linux-mint-wayland"
    }

    fn ui(&self, action: &str, args: &Value) -> PlatformResult<String> {
        ui_tool(action, args)
    }

    fn mouse(&self, action: &str, args: &Value) -> PlatformResult<String> {
        mouse_impl(action, args)
    }

    fn keyboard(&self, action: &str, args: &Value) -> PlatformResult<String> {
        keyboard_impl(action, args)
    }

    fn screenshot(&self, args: &Value) -> PlatformResult<String> {
        screenshot_impl(args)
    }

    fn ocr(&self, args: &Value) -> PlatformResult<String> {
        ocr_impl(args)
    }

    fn clipboard(&self, action: &str, text: Option<&str>) -> PlatformResult<String> {
        clipboard_impl(action, text)
    }

    fn apps(&self, action: &str, args: &Value) -> PlatformResult<String> {
        apps_tool(action, args)
    }

    fn windows(&self, action: &str, args: &Value) -> PlatformResult<String> {
        windows_tool(action, args)
    }

    fn display(&self, action: &str, args: &Value) -> PlatformResult<String> {
        display_tool(action, args)
    }

    fn power(&self, action: &str, args: &Value) -> PlatformResult<String> {
        power_tool(action, args)
    }

    fn network(&self, action: &str, args: &Value) -> PlatformResult<String> {
        network_tool(action, args)
    }

    fn notify(&self, title: &str, message: &str) -> PlatformResult<String> {
        notify_send(title, message)
    }

    fn notify_action(&self, action: &str, args: &Value) -> PlatformResult<String> {
        notify_action(action, args)
    }

    fn file_index_search(&self, query: &str, limit: usize, scope: &str) -> PlatformResult<String> {
        file_index_search_impl(query, limit, scope)
    }

    fn autostart(&self, action: &str, args: &Value) -> PlatformResult<String> {
        autostart_tool(action, args)
    }

    fn script(&self, lang: &str, source: &str) -> PlatformResult<String> {
        script_impl(lang, source)
    }

    fn shortcut(&self, action: &str, args: &Value) -> PlatformResult<String> {
        shortcut_tool(action, args)
    }

    fn permissions(&self) -> PlatformResult<String> {
        Ok(permissions_summary())
    }

    fn system_report(&self) -> PlatformResult<String> {
        system_report_with(&json!({}))
    }

    fn system_report_with(&self, args: &Value) -> PlatformResult<String> {
        system_report_with(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_validation_accepts_only_cinnamon_scales() {
        for ok in [1.0, 1.25, 1.5, 2.0] {
            assert!(validate_scale(ok).is_ok(), "{ok}");
        }
        let error = validate_scale(1.75).unwrap_err().0;
        assert!(error.contains("1, 1.25, 1.5, 2"), "{error}");
    }

    #[test]
    fn url_host_and_local_detection() {
        assert_eq!(url_host("https://example.com:8443/path").as_deref(), Some("example.com"));
        assert!(is_local_host("127.0.0.1"));
        assert!(is_local_host("192.168.1.122"));
        assert!(is_local_host("10.1.2.3"));
        assert!(!is_local_host("example.com"));
    }
}
