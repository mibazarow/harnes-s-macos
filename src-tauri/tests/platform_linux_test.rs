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
    assert!(tm.unwrap_err().0.contains("Time Machine"));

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
