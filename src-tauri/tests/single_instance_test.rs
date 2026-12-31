use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static SERIAL: Mutex<()> = Mutex::new(());

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_harness-tauri")
}

fn live_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some()
}

fn read_pid(data_dir: &Path) -> Option<u32> {
    std::fs::read_to_string(data_dir.join("harness.pid"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
}

fn wait_pid(data_dir: &Path, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(pid) = read_pid(data_dir)
            && proc_is_harness(pid)
        {
            return Some(pid);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn proc_is_harness(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| String::from_utf8_lossy(&bytes).contains("harness-tauri"))
        .unwrap_or(false)
}

fn spawn_hidden(data_dir: &Path) -> Child {
    let _ = std::fs::create_dir_all(data_dir.join("database"));
    Command::new(bin())
        .arg("--hidden")
        .env("HARNESS_DATA_DIR", data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn harness-tauri")
}

struct KillGuard {
    pid: u32,
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if proc_is_harness(self.pid) {
            let _ = Command::new("kill")
                .args(["-TERM", &self.pid.to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && Path::new(&format!("/proc/{}", self.pid)).exists() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[test]
fn second_launch_exits_fast_and_keeps_pid_file_of_first() {
    let _serial = SERIAL.lock().unwrap();
    if !live_session() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut first = spawn_hidden(dir.path());
    let pid = match wait_pid(dir.path(), Duration::from_secs(15)) {
        Some(pid) => pid,
        None => {
            let _ = first.kill();
            panic!("first instance did not write harness.pid in 15s");
        }
    };
    assert_eq!(pid, first.id());
    let _guard = KillGuard { pid };

    let started = Instant::now();
    let second = Command::new(bin())
        .arg("--hidden")
        .env("HARNESS_DATA_DIR", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn second harness-tauri");
    assert!(second.success(), "second instance exited non-zero: {second:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "second instance took {:?}",
        started.elapsed()
    );
    assert!(proc_is_harness(pid), "first instance died");
    assert_eq!(read_pid(dir.path()), Some(pid), "pid file was overwritten");

    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && dir.path().join("harness.pid").exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!dir.path().join("harness.pid").exists(), "pid file left after SIGTERM");
    let _ = first.wait();
}

#[test]
fn five_simultaneous_launches_leave_exactly_one_instance() {
    let _serial = SERIAL.lock().unwrap();
    if !live_session() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut children: Vec<Child> = (0..5).map(|_| spawn_hidden(dir.path())).collect();
    let Some(pid) = wait_pid(dir.path(), Duration::from_secs(15)) else {
        for child in &mut children {
            let _ = child.kill();
        }
        panic!("no instance acquired harness.pid in 15s");
    };
    let _guard = KillGuard { pid };

    std::thread::sleep(Duration::from_millis(1_500));
    let mut alive = Vec::new();
    for child in &mut children {
        match child.try_wait().expect("try_wait") {
            None => alive.push(child.id()),
            Some(status) => assert!(status.success(), "loser exited non-zero: {status:?}"),
        }
    }
    assert_eq!(alive, vec![pid], "expected exactly one live instance, got {alive:?}");
    assert_eq!(read_pid(dir.path()), Some(pid));

    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && dir.path().join("harness.pid").exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!dir.path().join("harness.pid").exists(), "pid file left after SIGTERM");
    for child in &mut children {
        let _ = child.wait();
    }
}
