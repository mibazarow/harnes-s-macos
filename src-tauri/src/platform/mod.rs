//! Platform seam (`PlatformOps`) for native "hands".
//!
//! Core agent/tools stay platform-independent and only talk to this trait. No OS-specific
//! code lives in the tree yet: the default implementation is a neutral stub that answers
//! honestly on every OS. Native backends (Windows, macOS, Linux) are added later as
//! separate modules selected by `current()`; they will not leak into the core.

use serde_json::Value;

#[derive(Debug, Clone)]
pub struct PlatformError(pub String);

impl std::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for PlatformError {}

pub type PlatformResult<T> = Result<T, PlatformError>;

/// Every OS capability the agent may ask for. A future Windows implementation maps
/// these to Win32/UI Automation, clipboard, screen capture, OCR, etc.; macOS/Linux
/// implementations map the same methods to their own APIs.
pub trait PlatformOps: Send + Sync {
    fn name(&self) -> &'static str;
    fn ui(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn mouse(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn keyboard(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn screenshot(&self, args: &Value) -> PlatformResult<String>;
    fn ocr(&self, args: &Value) -> PlatformResult<String>;
    fn clipboard(&self, action: &str, text: Option<&str>) -> PlatformResult<String>;
    fn apps(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn windows(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn display(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn power(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn network(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn notify(&self, title: &str, message: &str) -> PlatformResult<String>;
    fn file_index_search(&self, query: &str, limit: usize) -> PlatformResult<String>;
    fn autostart(&self, action: &str, args: &Value) -> PlatformResult<String>;
    fn script(&self, lang: &str, source: &str) -> PlatformResult<String>;
    fn permissions(&self) -> PlatformResult<String>;
    fn system_report(&self) -> PlatformResult<String>;
}

/// Neutral stub for all targets: compiles everywhere, contains no macOS/Linux/Windows
/// APIs, and never pretends an OS action happened.
#[derive(Default)]
pub struct UnimplementedPlatformOps;

fn unavailable(feature: &str) -> PlatformResult<String> {
    Err(PlatformError(format!(
        "{feature}: системный бэкенд для этой ОС пока не подключён. Ядро и инструменты работают платформонезависимо; нативная реализация PlatformOps добавляется отдельно для Windows/macOS/Linux."
    )))
}

impl PlatformOps for UnimplementedPlatformOps {
    fn name(&self) -> &'static str { "portable-stub" }
    fn ui(&self, _: &str, _: &Value) -> PlatformResult<String> { unavailable("ui") }
    fn mouse(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("mouse {action}")) }
    fn keyboard(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("keyboard {action}")) }
    fn screenshot(&self, _: &Value) -> PlatformResult<String> { unavailable("screenshot") }
    fn ocr(&self, _: &Value) -> PlatformResult<String> { unavailable("ocr") }
    fn clipboard(&self, action: &str, _: Option<&str>) -> PlatformResult<String> { unavailable(&format!("clipboard {action}")) }
    fn apps(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("apps {action}")) }
    fn windows(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("windows {action}")) }
    fn display(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("display {action}")) }
    fn power(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("power {action}")) }
    fn network(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("network {action}")) }
    fn notify(&self, _: &str, _: &str) -> PlatformResult<String> { unavailable("notify") }
    fn file_index_search(&self, _: &str, _: usize) -> PlatformResult<String> { unavailable("file_index_search") }
    fn autostart(&self, action: &str, _: &Value) -> PlatformResult<String> { unavailable(&format!("autostart {action}")) }
    fn script(&self, lang: &str, _: &str) -> PlatformResult<String> { unavailable(&format!("script {lang}")) }
    fn permissions(&self) -> PlatformResult<String> { unavailable("permissions") }
    fn system_report(&self) -> PlatformResult<String> { unavailable("system_report") }
}

static PORTABLE: UnimplementedPlatformOps = UnimplementedPlatformOps;

pub fn current() -> &'static dyn PlatformOps {
    &PORTABLE
}
