use harness_tauri_lib::storage::Storage;
use image::GenericImageView;
use harness_tauri_lib::tools::portable;
use serde_json::json;

#[test]
fn unified_patch_applies_context_add_delete() {
    let original = "one\ntwo\nthree\nfour\n";
    let patch = "--- a/file\n+++ b/file\n@@ -2,3 +2,4 @@\n two\n-three\n+THREE\n+extra\n four\n";
    let result = portable::apply_unified_patch(original, patch).unwrap();
    assert_eq!(result, "one\ntwo\nTHREE\nextra\nfour\n");
    let bad = "--- a/file\n+++ b/file\n@@ -2,1 +2,1 @@\n-nope\n+x\n";
    assert!(portable::apply_unified_patch(original, bad).unwrap_err().contains("не совпала"));
}

#[test]
fn doc_write_docx_rtf_pdf_html_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let markdown = "# Заголовок\n\nПривет, мир\nвторая строка";
    let docx = dir.path().join("test.docx");
    portable::doc_write(&docx, markdown).unwrap();
    let text = portable::doc_read(&docx, &json!({})).unwrap();
    assert!(text.contains("Привет, мир"));
    assert!(text.contains("Заголовок"));

    let rtf = dir.path().join("test.rtf");
    portable::doc_write(&rtf, markdown).unwrap();
    let rtf_text = portable::doc_read(&rtf, &json!({})).unwrap();
    assert!(rtf_text.contains("Привет"));

    let pdf = dir.path().join("test.pdf");
    portable::doc_write(&pdf, "Hello PDF\nsecond line").unwrap();
    let bytes = std::fs::read(&pdf).unwrap();
    assert!(bytes.starts_with(b"%PDF"));

    let html = dir.path().join("test.html");
    portable::doc_write(&html, "# H1\n\ntext").unwrap();
    let html_text = std::fs::read_to_string(&html).unwrap();
    assert!(html_text.contains("<h1>H1</h1>"));
    assert!(portable::doc_read(&html, &json!({})).unwrap().contains("text"));
}

#[test]
fn image_read_info_resize_crop_rotate() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.png");
    let image = image::RgbaImage::from_pixel(40, 20, image::Rgba([200, 100, 50, 255]));
    image.save(&source).unwrap();
    let artifacts = dir.path().join("artifacts");
    let info = portable::image_read(&source, &json!({"info": true}), &artifacts).unwrap();
    assert!(info.contains("40x20"));
    let result = portable::image_read(&source, &json!({"width": 20, "crop_x": 0, "crop_y": 0, "crop_w": 20, "crop_h": 10}), &artifacts).unwrap();
    assert!(result.contains("[image: "));
    let output = result.lines().last().unwrap().trim_start_matches("[image: ").trim_end_matches(']');
    let rendered = image::open(output).unwrap();
    assert_eq!(rendered.dimensions(), (20, 10));
    let rotated = portable::image_read(&source, &json!({"rotate": 90}), &artifacts).unwrap();
    assert!(rotated.contains("20x40"));
}

#[test]
fn learned_skills_save_list_read_patch_and_scrub_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_memory().unwrap();
    storage.save_secret("api", "super_secret_value", None).unwrap();
    let save = json!({
        "action": "save", "name": "deploy-check", "description": "Проверка деплоя",
        "body": "1. Собери\n2. Проверь super_secret_value\n3. Выкати"
    });
    let result = portable::learned_skills(dir.path(), &storage, &save).unwrap();
    assert!(result.contains("сохранён"));
    let list = portable::learned_skills(dir.path(), &storage, &json!({"action": "list"})).unwrap();
    assert!(list.contains("deploy-check"));
    let read = portable::learned_skills(dir.path(), &storage, &json!({"action": "read", "name": "deploy-check"})).unwrap();
    assert!(read.contains("[секрет]"));
    assert!(!read.contains("super_secret_value"));
    let patch = json!({"action": "patch", "name": "deploy-check", "old": "Выкати", "new": "Выкати и проверь"});
    portable::learned_skills(dir.path(), &storage, &patch).unwrap();
    let read = portable::learned_skills(dir.path(), &storage, &json!({"action": "read", "name": "deploy-check"})).unwrap();
    assert!(read.contains("Выкати и проверь"));
    // Hand edit locks the skill against overwrite/patch.
    let path = dir.path().join("config/learned-skills/deploy-check.json");
    let mut value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["body"] = json!("edited by hand");
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
    let locked = portable::learned_skills(dir.path(), &storage, &save).unwrap_err();
    assert!(locked.contains("правили руками"), "{locked}");
}
