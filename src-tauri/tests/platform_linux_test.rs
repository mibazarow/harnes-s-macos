use harness_tauri_lib::platform;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn platform_linux_reports_truthfully() {
    let platform = platform::current();
    assert_ne!(platform.name(), "portable-stub");
    let perms = platform.permissions().expect("permissions");
    let lower = perms.to_lowercase();
    assert!(lower.contains("wayland") || lower.contains("x11"), "{perms}");
    assert!(lower.contains("notify-send") || lower.contains("wl-copy"), "{perms}");
    assert!(perms.contains("ОС:") || perms.contains("OC:"), "{perms}");
    assert!(perms.contains("Сессия:"), "{perms}");
    let report = platform.system_report().expect("system report");
    assert!(report.contains("## info"), "{report}");
    assert!(report.contains("## cpu"), "{report}");
    assert!(report.contains("## memory"), "{report}");
    assert!(report.contains("## disk"), "{report}");
    assert!(report.contains("## processes"), "{report}");
}

#[test]
fn platform_linux_honest_refusals() {
    let p = platform::current();
    let windows = p.windows("list", &json!({}));
    assert!(windows.is_err(), "{windows:?}");
    let windows_error = windows.unwrap_err().0.to_lowercase();
    assert!(windows_error.contains("wayland") || windows_error.contains("окон"), "{windows_error}");

    let ocr = p.ocr(&json!({"path": "/nonexistent-harness-ocr-file.png"}));
    assert!(ocr.is_err(), "{ocr:?}");
    let ocr_error = ocr.unwrap_err().0.to_lowercase();
    assert!(
        ocr_error.contains("tesseract") || ocr_error.contains("не найден") || ocr_error.contains("файл"),
        "{ocr_error}"
    );

    let script = p.script("applescript", "return 1");
    assert!(script.is_err(), "{script:?}");
    assert!(script.unwrap_err().0.to_lowercase().contains("applescript"));

    let brightness = p.power("brightness", &json!({"value": 50, "display": 1}));
    assert!(brightness.is_err(), "{brightness:?}");
    let brightness_error = brightness.unwrap_err().0.to_lowercase();
    assert!(
        brightness_error.contains("ddcutil") || brightness_error.contains("яркость"),
        "{brightness_error}"
    );

    let tm = p.autostart("tm_status", &json!({}));
    assert!(tm.is_err(), "{tm:?}");
    let tm_error = tm.unwrap_err().0;
    assert!(tm_error.contains("неизвестное действие"), "{tm_error}");
    assert!(!tm_error.contains("Time Machine"), "{tm_error}");

    let notify_read = p.notify_action("read", &json!({}));
    assert!(notify_read.is_err(), "{notify_read:?}");
    assert!(notify_read.unwrap_err().0.contains("D-Bus"));
}

#[test]
fn plocate_scope_filters_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(home.join("sub")).unwrap();
    let inside = home.join("target-file.txt");
    fs::write(&inside, b"x").unwrap();
    let outside = dir.path().join("outside-target.txt");
    fs::write(&outside, b"y").unwrap();
    let second_inside = home.join("sub/other-target.txt");
    fs::write(&second_inside, b"z").unwrap();
    let fixture = dir.path().join("fake-plocate");
    let content = format!(
        "#!/bin/sh\nprintf '%s\\n' '{}' '{}' '{}' '{}'\n",
        inside.display(),
        outside.display(),
        second_inside.display(),
        inside.display()
    );
    fs::write(&fixture, content).unwrap();
    let mut perms = fs::metadata(&fixture).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fixture, perms).unwrap();

    let home_result = platform::linux::search_index_with("target", "home", 1, &fixture, &home).unwrap();
    assert!(home_result.contains("Найдено: 1"), "{home_result}");
    assert!(home_result.contains(&inside.display().to_string()), "{home_result}");
    assert!(!home_result.contains("outside-target"), "{home_result}");

    let computer_result = platform::linux::search_index_with("target", "computer", 10, &fixture, &home).unwrap();
    assert!(computer_result.contains("outside-target"), "{computer_result}");

    let absolute_scope = dir.path().to_string_lossy().to_string();
    let absolute_result = platform::linux::search_index_with("target", &absolute_scope, 10, &fixture, &home).unwrap();
    assert!(absolute_result.contains("outside-target"), "{absolute_result}");

    let network = platform::linux::search_index_with("target", "network", 5, &fixture, &home);
    assert!(network.is_err());

    // plocate rc=1 with no output means "no matches", not an error.
    let empty_fixture = dir.path().join("empty-plocate");
    fs::write(&empty_fixture, "#!/bin/sh\nexit 1\n").unwrap();
    let mut perms = fs::metadata(&empty_fixture).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&empty_fixture, perms).unwrap();
    let empty_result = platform::linux::search_index_with("definitely-absent-name", "home", 10, &empty_fixture, &home)
        .expect("empty plocate result must not be an error");
    assert!(empty_result.contains("Ничего не найдено"), "{empty_result}");

    // A real failure (non-empty stderr / non-1 exit code) stays a visible error.
    let broken_fixture = dir.path().join("broken-plocate");
    fs::write(&broken_fixture, "#!/bin/sh\necho 'boom' >&2\nexit 2\n").unwrap();
    let mut perms = fs::metadata(&broken_fixture).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&broken_fixture, perms).unwrap();
    let broken = platform::linux::search_index_with("target", "home", 10, &broken_fixture, &home);
    let broken_error = broken.expect_err("real plocate error must stay an error").0;
    assert!(broken_error.contains("plocate завершился с ошибкой"), "{broken_error}");
    assert!(broken_error.contains("boom"), "{broken_error}");
}

#[test]
fn display_scale_validation() {
    let direct = platform::linux::validate_scale(1.75).unwrap_err().0;
    assert!(direct.contains("1, 1.25, 1.5, 2"), "{direct}");
    assert!(platform::linux::validate_scale(1.5).is_ok());

    let p = platform::current();
    let error = p
        .display(
            "set_mode",
            &json!({"display": 0, "width": 1920, "height": 1080, "scale": 1.75, "confirm": true}),
        )
        .unwrap_err()
        .0;
    assert!(error.contains("1.25"), "{error}");
    assert!(error.contains("1.5"), "{error}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn clipboard_roundtrip() {
    let p = platform::current();
    let original = p.clipboard("read", None).ok();
    let text = "HARNESS-S clipboard проверка";
    p.clipboard("write", Some(text)).expect("clipboard write");
    let got = p.clipboard("read", None).expect("clipboard read");
    assert_eq!(got, text);
    let types = p.clipboard("types", None).expect("clipboard types");
    assert!(!types.trim().is_empty());
    if let Some(original) = original {
        let _ = p.clipboard("write", Some(&original));
    } else {
        let _ = p.clipboard("clear", None);
    }
}

#[test]
#[ignore = "требует живой графической сессии"]
fn screenshot_writes_png() {
    let p = platform::current();
    let path = p
        .screenshot(&json!({"clip": {"x": 0, "y": 0, "width": 200, "height": 120}}))
        .expect("screenshot");
    let bytes = fs::read(&path).expect("screenshot file");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "PNG signature");
    let (width, height) = image::image_dimensions(&path).expect("png dimensions");
    assert!(width > 0 && height > 0, "{width}x{height}");
    let _ = fs::remove_file(&path);
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_display_list_reads_config() {
    let p = platform::current();
    let listing = p.display("list", &json!({})).expect("display list");
    assert!(listing.contains("Источник: org.cinnamon.Muffin.DisplayConfig"), "{listing}");
    assert!(listing.contains("Мониторов: 3"), "{listing}");
    assert!(listing.contains("eDP-1"), "{listing}");
    assert!(listing.contains("допустимые масштабы Cinnamon: 1, 1.25, 1.5, 2"), "{listing}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_ui_tree_reads_atspi() {
    let p = platform::current();
    let payload = p.ui("tree", &json!({"app": "nemo-desktop", "depth": 1, "max_nodes": 20})).expect("ui tree");
    assert!(payload.contains("AT-SPI приложение: nemo-desktop"), "{payload}");
    assert!(payload.contains("frame") || payload.contains("panel"), "{payload}");
    let apps = p.apps("list", &json!({})).expect("apps list");
    assert!(apps.contains("AT-SPI"), "{apps}");
    assert!(apps.contains("nemo-desktop"), "{apps}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_smoke_system_network_power_spotlight_shortcut() {
    let p = platform::current();
    assert!(p.permissions().expect("permissions").contains("Сессия: Wayland"));
    assert!(p.system_report().expect("system").contains("## info"));
    let pwr = p.power("status", &json!({})).expect("power status");
    assert!(pwr.to_lowercase().contains("батарея") || pwr.to_lowercase().contains("батареи"), "{pwr}");
    let ports = p.network("ports", &json!({})).expect("network ports");
    assert!(!ports.trim().is_empty());
    let proxy = p.network("proxy", &json!({})).expect("network proxy");
    assert!(proxy.contains("Системный прокси"), "{proxy}");
    let vpn = p.network("vpn", &json!({})).expect("network vpn");
    assert!(vpn.to_lowercase().contains("vpn"), "{vpn}");
    let ping = p.network("ping", &json!({"host": "127.0.0.1", "count": 1, "timeout_ms": 1000})).expect("ping");
    assert!(ping.contains("packet loss") || ping.to_lowercase().contains("rtt"), "{ping}");
    let found = p.file_index_search("harness", 5, "home").expect("spotlight");
    assert!(found.contains("Найдено") || found.contains("Ничего не найдено"), "{found}");
    let shortcuts = p.shortcut("list", &json!({})).expect("shortcut list");
    assert!(shortcuts.contains("Приложений"), "{shortcuts}");
    let agents = p.autostart("agents", &json!({"limit": 5})).expect("agents");
    assert!(!agents.trim().is_empty());
    let notify = p.notify_action("send", &json!({"title": "HARNESS-S", "body": "проверка"}));
    assert!(notify.is_ok(), "{notify:?}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_autostart_login_item_creates_valid_file() {
    let p = platform::current();
    let home = std::env::var("HOME").expect("HOME");
    let path = std::path::PathBuf::from(&home).join(".config/autostart/harness.desktop");
    let off = p.autostart("login_item", &json!({"value": "off"})).expect("login_item off");
    assert!(!off.is_empty());
    assert!(!path.exists(), "{}", path.display());
    let on = p.autostart("login_item", &json!({"value": "on"})).expect("login_item on");
    assert!(on.contains("Автозапуск включён"), "{on}");
    let content = fs::read_to_string(&path).expect("autostart file");
    assert!(content.contains("Exec=/usr/bin/harness-tauri --hidden"), "{content}");
    assert!(content.contains("X-GNOME-Autostart-Delay=8"), "{content}");
    assert!(content.contains("X-GNOME-Autostart-enabled=true"), "{content}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_display_apply_identical_and_restore_last() {
    let p = platform::current();
    let before = p.display("list", &json!({})).expect("display list before");
    // Parse display 0 logical position from the list output: "позиция (x, y)".
    let idx = before.find("[0]").expect("display 0");
    let tail = &before[idx..];
    let pos_marker = "позиция (";
    let start = tail.find(pos_marker).expect("позиция") + pos_marker.len();
    let rest = &tail[start..];
    let end = rest.find(')').expect("position end");
    let coords: Vec<i64> = rest[..end]
        .split(',')
        .map(|part| part.trim().parse().expect("coordinate"))
        .collect();
    assert_eq!(coords.len(), 2, "{rest}");
    let applied = p
        .display("arrangement", &json!({"display": 0, "x": coords[0], "y": coords[1], "confirm": true}))
        .expect("apply identical arrangement");
    assert!(applied.contains("Раскладка обновлена"), "{applied}");
    let restored = p
        .display("restore_last", &json!({"confirm": true}))
        .expect("restore_last");
    assert!(restored.contains("восстановлена"), "{restored}");
    let after = p.display("list", &json!({})).expect("display list after");
    assert!(after.contains("Мониторов: 3"), "{after}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_ocr_reads_a_cropped_screenshot() {
    let p = platform::current();
    let shot = p
        .screenshot(&json!({"clip": {"x": 320, "y": 1500, "width": 400, "height": 160}}))
        .expect("screenshot clip");
    let (width, height) = image::image_dimensions(&shot).expect("png size");
    assert!(width >= 300 && height >= 100, "{width}x{height}");
    let text = p
        .ocr(&json!({"path": shot, "lang": ["ru", "en"], "coords": true, "hit": true}))
        .expect("ocr");
    assert!(text.contains("[pixel boxes]"), "{text}");
    let _ = fs::remove_file(&shot);
}

#[test]
#[ignore = "требует живой графической сессии"]
fn live_power_and_network_extras() {
    use std::process::Command;
    let p = platform::current();

    // brightness: remember current value, set 50%, restore.
    let current = Command::new("brightnessctl").args(["-d", "amdgpu_bl2", "get"]).output().ok()
        .and_then(|o| String::from_utf8(o.stdout).ok()).and_then(|s| s.trim().parse::<u64>().ok());
    let maximum = Command::new("brightnessctl").args(["-d", "amdgpu_bl2", "max"]).output().ok()
        .and_then(|o| String::from_utf8(o.stdout).ok()).and_then(|s| s.trim().parse::<u64>().ok());
    let bright = p.power("brightness", &json!({"value": 50})).expect("brightness 50");
    assert!(bright.contains("50%"), "{bright}");
    if let (Some(current), Some(maximum)) = (current, maximum) {
        if maximum > 0 {
            let restored = ((current as f64 / maximum as f64) * 100.0).round() as u64;
            let _ = p.power("brightness", &json!({"value": restored}));
        }
    }

    // volume/mute roundtrip
    if std::path::Path::new("/usr/bin/wpctl").exists() {
        if let Ok(out) = Command::new("wpctl").args(["get-volume", "@DEFAULT_AUDIO_SINK@"]).output() {
            let text = String::from_utf8_lossy(&out.stdout);
            let original = text.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok());
            let vol = p.power("volume", &json!({"value": 35})).expect("volume 35");
            assert!(vol.contains("35%"), "{vol}");
            if let Some(original) = original {
                let percent = (original * 100.0).round() as u64;
                let _ = p.power("volume", &json!({"value": percent}));
            }
        }
        let muted = p.power("mute", &json!({"value": "on"})).expect("mute on");
        assert!(muted.contains("Mute"), "{muted}");
        let unmuted = p.power("mute", &json!({"value": "off"})).expect("mute off");
        assert!(unmuted.contains("Mute"), "{unmuted}");
    }

    // network: interfaces, dns, local http (no proxy), wifi scan
    let interfaces = p.network("interfaces", &json!({})).expect("interfaces");
    assert!(interfaces.contains("lo:"), "{interfaces}");
    let dns = p.network("dns", &json!({"host": "localhost"})).expect("dns localhost");
    assert!(!dns.trim().is_empty());
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local http");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = stream.flush();
        }
    });
    let http = p.network("http", &json!({"url": format!("http://127.0.0.1:{port}/"), "method": "GET"})).expect("http");
    assert!(http.contains("200"), "{http}");
    let wifi = p.network("wifi", &json!({"scan": true})).expect("wifi scan");
    assert!(wifi.contains("ssid=") || wifi.contains("не найдены"), "{wifi}");
}

#[test]
#[ignore = "требует живой графической сессии"]
fn full_screenshot_is_downscaled_to_logical_size() {
    let p = platform::current();
    let path = p.screenshot(&json!({})).expect("full screenshot");
    let (width, height) = image::image_dimensions(&path).expect("png size");
    let size = fs::metadata(&path).expect("png metadata").len();
    assert!(width < 6000 && height < 4440, "expected downscaled screenshot, got {width}x{height}");
    assert!(size < 15_000_000, "screenshot too large: {size} bytes for {width}x{height}");
    let _ = fs::remove_file(&path);
}
