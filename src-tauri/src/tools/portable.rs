//! Portable implementations of document/image/patch/learned-skill/browser helpers.
//! No OS-specific APIs: zip, image and printpdf crates cover Windows/macOS/Linux.

use crate::storage::{now_iso8601, sha256_hex, Storage};
use image::{imageops, DynamicImage, GenericImageView, Rgba, RgbaImage};
use regex::Regex;
use serde_json::Value;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------- unified diff (pure Rust, portable) ----------

pub fn apply_unified_patch(original: &str, patch: &str) -> Result<String, String> {
    let old_lines: Vec<&str> = original.split('\n').collect();
    let patch_lines: Vec<&str> = patch.lines().collect();
    let hunk_re = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").map_err(|e| e.to_string())?;
    let mut out: Vec<String> = Vec::new();
    let mut cursor = 0usize; // index in old_lines
    let mut index = 0usize;
    let mut applied = 0usize;
    while index < patch_lines.len() {
        let line = patch_lines[index];
        let Some(caps) = hunk_re.captures(line) else { index += 1; continue };
        let old_start: usize = caps[1].parse().unwrap_or(1);
        let target = old_start.saturating_sub(1);
        if target < cursor { return Err("патч: пересекающиеся или обратные hunks".into()); }
        while cursor < target && cursor < old_lines.len() {
            out.push(old_lines[cursor].to_string());
            cursor += 1;
        }
        index += 1;
        let mut new_line_no = cursor;
        while index < patch_lines.len() {
            let pline = patch_lines[index];
            if pline.starts_with("@@ ") || pline.starts_with("diff --git ") || pline.starts_with("--- ") || pline.starts_with("+++ ") {
                break;
            }
            if pline.starts_with('\\') { index += 1; continue; }
            let (tag, body) = if let Some(rest) = pline.strip_prefix(' ') {
                (' ', rest)
            } else if let Some(rest) = pline.strip_prefix('-') {
                ('-', rest)
            } else if let Some(rest) = pline.strip_prefix('+') {
                ('+', rest)
            } else if pline.is_empty() {
                // Trailing blank line in a hunk means an empty context line in some editors.
                index += 1; continue;
            } else {
                break;
            };
            match tag {
                ' ' => {
                    if cursor >= old_lines.len() || old_lines[cursor] != body {
                        return Err(format!("патч: контекст не совпал на строке {}", new_line_no + 1));
                    }
                    out.push(body.to_string());
                    cursor += 1;
                    new_line_no += 1;
                }
                '-' => {
                    if cursor >= old_lines.len() || old_lines[cursor] != body {
                        return Err(format!("патч: удаляемая строка не совпала на строке {}", new_line_no + 1));
                    }
                    cursor += 1;
                }
                '+' => {
                    out.push(body.to_string());
                    new_line_no += 1;
                }
                _ => {}
            }
            index += 1;
            applied += 1;
        }
    }
    if applied == 0 { return Err("патч не содержит hunks (@@ ... @@)".into()); }
    while cursor < old_lines.len() {
        out.push(old_lines[cursor].to_string());
        cursor += 1;
    }
    Ok(out.join("\n"))
}

// ---------- documents ----------

pub fn doc_read(path: &Path, args: &Value) -> Result<String, String> {
    if !path.exists() { return Err(format!("Файл не найден: {}", path.display())); }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let result = match ext.as_str() {
        "pdf" => read_pdf(path, args)?,
        "docx" => zip_text(path, "word/document.xml", &[("</w:p>", "\n"), ("</w:tr>", "\n"), ("<w:tab/>", "\t"), ("<w:br/>", "\n")])?,
        "odt" => zip_text(path, "content.xml", &[("</text:p>", "\n"), ("</text:h>", "\n")])?,
        "pptx" => read_pptx(path)?,
        "xlsx" => read_xlsx(path, args.get("formulas").and_then(Value::as_bool).unwrap_or(false))?,
        "rtf" => read_rtf(path)?,
        "md" | "markdown" | "txt" | "csv" | "json" | "xml" | "html" | "htm" | "log" | "yaml" | "yml" => {
            let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            let offset = args.get("offset").and_then(Value::as_i64).unwrap_or(1);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            let lines: Vec<&str> = text.lines().collect();
            let start = (offset.max(1) as usize).saturating_sub(1).min(lines.len());
            let end = (start + limit).min(lines.len());
            let mut body = lines[start..end].join("\n");
            if end < lines.len() { body.push_str(&format!("\n[обрезано: показано до строки {end} из {}]", lines.len())); }
            body
        }
        _ => return Err(format!("Формат .{ext} не поддержан. Есть: pdf, docx, xlsx, pptx, odt, rtf, md, txt, csv, json, xml, html.")),
    };
    let count = result.chars().count();
    if count > 30_000 {
        Ok(format!("{}\n[документ обрезан на 30 000 символов; для PDF читай по страницам через page_from/page_to]", result.chars().take(30_000).collect::<String>()))
    } else if result.trim().is_empty() {
        Ok("(пусто)".into())
    } else { Ok(result) }
}

fn read_pdf(path: &Path, args: &Value) -> Result<String, String> {
    let from = args.get("page_from").and_then(Value::as_i64).unwrap_or(1).max(1);
    let to = args.get("page_to").and_then(Value::as_i64);
    let output = std::process::Command::new("pdftotext")
        .arg("-layout").arg("-f").arg(from.to_string())
        .args(to.map(|value| vec!["-l".to_string(), value.max(from).to_string()]).unwrap_or_default())
        .arg(path).arg("-").output();
    match output {
        Ok(output) => {
            if !output.status.success() {
                return Err(format!("pdftotext: {}", String::from_utf8_lossy(&output.stderr).chars().take(300).collect::<String>()));
            }
            let body = String::from_utf8_lossy(&output.stdout).to_string();
            if body.trim().is_empty() {
                return Ok(format!("PDF: текстовый слой пуст (скан?) — страница {from}"));
            }
            let mut header = "PDF".to_string();
            if let Some(to) = to { header.push_str(&format!(", страницы {from}–{}", to.max(from))); }
            Ok(format!("{header}\n{body}"))
        }
        Err(_) => Err("Нужен poppler (`pdftotext` в PATH): Windows — poppler for windows, macOS — brew install poppler, Linux — пакет poppler-utils.".into()),
    }
}

fn open_zip(path: &Path) -> Result<zip::ZipArchive<std::fs::File>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    zip::ZipArchive::new(file).map_err(|e| format!("не удалось открыть zip-контейнер: {e}"))
}

fn zip_entry(path: &Path, name: &str) -> Result<Option<String>, String> {
    let mut archive = open_zip(path)?;
    match archive.by_name(name) {
        Ok(mut entry) => {
            let mut text = String::new();
            entry.read_to_string(&mut text).map_err(|e| e.to_string())?;
            Ok(Some(text))
        }
        Err(_) => Ok(None),
    }
}

fn zip_text(path: &Path, entry: &str, breaks: &[(&str, &str)]) -> Result<String, String> {
    let xml = zip_entry(path, entry)?.ok_or_else(|| format!("Не удалось прочитать {entry} из {}", path.display()))?;
    let mut text = xml;
    for (marker, replacement) in breaks { text = text.replace(marker, replacement); }
    let tags = Regex::new("<[^>]+>").unwrap();
    let text = decode_entities(&tags.replace_all(&text, ""));
    let spaces = Regex::new(r"[ \t]+").unwrap().replace_all(&text, " ").to_string();
    let newlines = Regex::new(r"\n{3,}").unwrap().replace_all(&spaces, "\n\n").to_string();
    Ok(newlines.trim().to_string())
}

fn read_pptx(path: &Path) -> Result<String, String> {
    let mut archive = open_zip(path)?;
    let mut slides: Vec<(usize, String)> = Vec::new();
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else { continue };
        let name = entry.name().to_string();
        if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
            let number: usize = name.trim_end_matches(".xml").trim_start_matches("ppt/slides/slide").parse().unwrap_or(0);
            slides.push((number, name));
        }
    }
    slides.sort();
    if slides.is_empty() { return Err(format!("Слайды не найдены в {}", path.display())); }
    let mut out = Vec::new();
    let slide_text = Regex::new(r"<a:t>([^<]*)</a:t>").unwrap();
    for (position, (_, name)) in slides.iter().enumerate() {
        let Some(xml) = zip_entry(path, name)? else { continue };
        let texts: Vec<String> = slide_text.captures_iter(&xml).map(|cap| decode_entities(&cap[1])).collect();
        if texts.is_empty() { continue; }
        out.push(format!("## Слайд {}", position + 1));
        out.push(texts.join("\n"));
    }
    Ok(if out.is_empty() { "Текст на слайдах не найден.".into() } else { out.join("\n") })
}

fn read_xlsx(path: &Path, formulas: bool) -> Result<String, String> {
    let shared = zip_entry(path, "xl/sharedStrings.xml")?.unwrap_or_default();
    let shared_re = Regex::new(r"<t[^>]*>([^<]*)</t>").unwrap();
    let strings: Vec<String> = shared_re.captures_iter(&shared).map(|cap| decode_entities(&cap[1])).collect();
    let mut archive = open_zip(path)?;
    let mut sheets: Vec<(usize, String)> = Vec::new();
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else { continue };
        let name = entry.name().to_string();
        if name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml") {
            let number = name.trim_end_matches(".xml").trim_start_matches("xl/worksheets/sheet").parse().unwrap_or(0);
            sheets.push((number, name));
        }
    }
    sheets.sort();
    let cell_re = Regex::new(r#"<c[^>]*?(?: t="([^"]+)")?[^>]*>(.*?)</c>"#).unwrap();
    let formula_re = Regex::new(r"<f[^>]*>([^<]*)</f>").unwrap();
    let value_re = Regex::new(r"<v>([^<]*)</v>").unwrap();
    let inline_re = Regex::new(r"<t[^>]*>([^<]*)</t>").unwrap();
    let mut out = Vec::new();
    for (number, name) in sheets {
        let Some(xml) = zip_entry(path, &name)? else { continue };
        out.push(format!("## Лист {number}"));
        for row in xml.split("</row>") {
            let mut values = Vec::new();
            for cap in cell_re.captures_iter(row) {
                let kind = cap.get(1).map(|m| m.as_str()).unwrap_or("");
                let inner = cap.get(2).map(|m| m.as_str()).unwrap_or("");
                let mut value = if formulas {
                    formula_re.captures(inner).map(|c| decode_entities(&c[1])).unwrap_or_default()
                } else { String::new() };
                if value.is_empty() {
                    let raw = value_re.captures(inner).map(|c| c[1].to_string())
                        .or_else(|| inline_re.captures(inner).map(|c| c[1].to_string()))
                        .unwrap_or_default();
                    value = match kind {
                        "s" => raw.parse::<usize>().ok().and_then(|i| strings.get(i).cloned()).unwrap_or(raw),
                        _ => decode_entities(&raw),
                    };
                }
                if !value.is_empty() { values.push(value); }
            }
            if !values.is_empty() { out.push(values.join(" | ")); }
        }
    }
    if out.is_empty() { Err(format!("xlsx: не найдено листов в {}", path.display())) } else { Ok(out.join("\n")) }
}

fn read_rtf(path: &Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    Ok(strip_rtf(&raw))
}

fn strip_rtf(raw: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && index + 1 < chars.len() {
            let next = chars[index + 1];
            if next == '\'' && index + 3 < chars.len() {
                let hex: String = chars[index + 2..index + 4].iter().collect();
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    out.push(byte as char);
                }
                index += 4;
                continue;
            }
            if next == '\\' || next == '{' || next == '}' { out.push(next); index += 2; continue; }
            if next == '~' { out.push(' '); index += 2; continue; }
            if next == '\n' || next == '\r' { out.push('\n'); index += 2; continue; }
            let mut end = index + 1;
            while end < chars.len() && chars[end].is_ascii_alphabetic() { end += 1; }
            let word: String = chars[index + 1..end].iter().collect();
            let mut num_end = end;
            if num_end < chars.len() && chars[num_end] == '-' { num_end += 1; }
            while num_end < chars.len() && chars[num_end].is_ascii_digit() { num_end += 1; }
            if word == "par" || word == "line" { out.push('\n'); }
            else if word == "tab" { out.push('\t'); }
            else if word == "u" {
                let number: i32 = chars[end..num_end].iter().collect::<String>().parse().unwrap_or(0);
                if let Some(ch) = char::from_u32(number.rem_euclid(65536) as u32) { out.push(ch); }
                end = num_end;
                if end < chars.len() && chars[end] == '?' { end += 1; }
            } else {
                end = num_end;
            }
            if end < chars.len() && chars[end] == ' ' { end += 1; }
            index = end;
            continue;
        }
        if ch == '{' || ch == '}' { index += 1; continue; }
        if ch != '\r' { out.push(ch); }
        index += 1;
    }
    let spaces = Regex::new(r"[ \t]+").unwrap().replace_all(&out, " ").to_string();
    let lines = Regex::new(r"\n{3,}").unwrap().replace_all(&spaces, "\n\n").to_string();
    lines.trim().to_string()
}

pub(crate) fn decode_entities(text: &str) -> String {
    let mut out = text
        .replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">")
        .replace("&quot;", "\"").replace("&apos;", "'").replace("&mdash;", "—").replace("&ndash;", "–")
        .replace("&laquo;", "«").replace("&raquo;", "»").replace("&hellip;", "…").replace("&copy;", "©")
        .replace("&trade;", "™").replace("&middot;", "·").replace("&times;", "×");
    let re = Regex::new(r"&#(x?[0-9A-Fa-f]+);").unwrap();
    while let Some(caps) = re.captures(&out) {
        let whole = caps.get(0).unwrap();
        let raw = caps.get(1).unwrap().as_str();
        let value = if raw.starts_with('x') || raw.starts_with('X') { u32::from_str_radix(&raw[1..], 16).ok() } else { raw.parse().ok() };
        let Some(ch) = value.and_then(char::from_u32) else { break };
        out.replace_range(whole.range(), &ch.to_string());
    }
    out
}

pub fn doc_write(path: &Path, content: &str) -> Result<String, String> {
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        "md" | "markdown" | "txt" => std::fs::write(path, content).map_err(|e| e.to_string())?,
        "html" | "htm" => std::fs::write(path, markdown_to_html(content)).map_err(|e| e.to_string())?,
        "docx" => write_docx(path, content)?,
        "rtf" => std::fs::write(path, markdown_to_rtf(content)).map_err(|e| e.to_string())?,
        "pdf" => write_pdf(path, content)?,
        _ => return Err(format!("Формат .{ext} не поддержан. Есть: docx, rtf, pdf, html, md, txt.")),
    }
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    Ok(format!("Собрано: {} ({} б, из markdown {} симв.)", path.display(), size, content.chars().count()))
}

fn markdown_lines(content: &str) -> Vec<(String, bool)> {
    content.lines().map(|line| {
        let clean = line.trim_start_matches('#').trim_start_matches(' ').trim_start_matches("- ").to_string();
        (clean, line.starts_with('#'))
    }).collect()
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn markdown_to_html(markdown: &str) -> String {
    let mut out = vec!["<html><head><meta charset=\"utf-8\"></head><body>".to_string()];
    let mut in_code = false;
    for line in markdown.lines() {
        if line.starts_with("```") { in_code = !in_code; out.push(if in_code { "<pre>" } else { "</pre>" }.into()); continue; }
        if in_code { out.push(xml_escape(line)); continue; }
        if let Some(rest) = line.strip_prefix("### ") { out.push(format!("<h3>{}</h3>", xml_escape(rest))); }
        else if let Some(rest) = line.strip_prefix("## ") { out.push(format!("<h2>{}</h2>", xml_escape(rest))); }
        else if let Some(rest) = line.strip_prefix("# ") { out.push(format!("<h1>{}</h1>", xml_escape(rest))); }
        else if line.trim().is_empty() { out.push("<p></p>".into()); }
        else { out.push(format!("<p>{}</p>", xml_escape(line))); }
    }
    out.push("</body></html>".into());
    out.join("\n")
}

fn write_docx(path: &Path, content: &str) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut document = String::from(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#);
    for (line, _) in markdown_lines(content) {
        document.push_str(&format!("<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>", xml_escape(&line)));
    }
    document.push_str("</w:body></w:document>");
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    zip.start_file("[Content_Types].xml", options).map_err(|e| e.to_string())?;
    zip.write_all(content_types.as_bytes()).map_err(|e| e.to_string())?;
    zip.start_file("_rels/.rels", options).map_err(|e| e.to_string())?;
    zip.write_all(rels.as_bytes()).map_err(|e| e.to_string())?;
    zip.start_file("word/document.xml", options).map_err(|e| e.to_string())?;
    zip.write_all(document.as_bytes()).map_err(|e| e.to_string())?;
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn rtf_escape(line: &str) -> String {
    let mut out = String::new();
    for ch in line.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            c if (c as u32) < 128 => out.push(c),
            c => out.push_str(&format!("\\u{}?", c as i32)),
        }
    }
    out
}

fn markdown_to_rtf(markdown: &str) -> String {
    let mut body = String::new();
    for (line, _) in markdown_lines(markdown) {
        body.push_str(&rtf_escape(&line));
        body.push_str("\\par\n");
    }
    format!("{{\\rtf1\\ansi\\deff0{{\\fonttbl{{\\f0 Courier New;}}}}\\f0\\fs22\n{body}}}")
}

fn write_pdf(path: &Path, content: &str) -> Result<(), String> {
    use printpdf::*;
    let font_bytes: &[u8] = include_bytes!("../../../src/assets/fonts/NordwandMono-Regular.ttf");
    let (doc, page, layer) = PdfDocument::new("HARNESS-S", Mm(210.0), Mm(297.0), "Layer 1");
    let font = doc.add_external_font(Cursor::new(font_bytes)).map_err(|e| format!("шрифт PDF: {e}"))?;
    let layer = doc.get_page(page).get_layer(layer);
    let mut y = 280.0f32;
    for line in markdown_lines(content).into_iter().map(|(line, _)| line) {
        if y < 15.0 { break; }
        let safe = line.replace(['\t', '\n'], " ");
        if !safe.is_empty() {
            layer.use_text(safe, 10.0, Mm(15.0), Mm(y), &font);
        }
        y -= 5.2;
    }
    let mut writer = std::io::BufWriter::new(std::fs::File::create(path).map_err(|e| e.to_string())?);
    doc.save(&mut writer).map_err(|e| format!("PDF: {e}"))?;
    Ok(())
}

// ---------- images ----------

pub fn image_read(path: &Path, args: &Value, artifacts_dir: &Path) -> Result<String, String> {
    if !path.exists() { return Err(format!("Файл не найден: {}", path.display())); }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let rendered_pdf: Option<PathBuf> = if ext == "pdf" {
        let page = args.get("page").and_then(Value::as_i64).unwrap_or(1).max(1);
        let dir = std::env::temp_dir().join(format!("harness-pdf-{}-{}", std::process::id(), page));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let prefix = dir.join("page");
        let output = std::process::Command::new("pdftoppm")
            .args(["-png", "-r", "150", "-f", &page.to_string(), "-l", &page.to_string()])
            .arg(path).arg(&prefix).output();
        match output {
            Ok(output) if output.status.success() => Some(std::fs::read_dir(&dir).ok().and_then(|entries| {
                entries.flatten().map(|entry| entry.path()).find(|entry| entry.extension().and_then(|e| e.to_str()) == Some("png"))
            }).ok_or_else(|| format!("pdftoppm не создал PNG для страницы {page}"))?),
            Ok(output) => return Err(format!("pdftoppm: {}", String::from_utf8_lossy(&output.stderr).chars().take(300).collect::<String>())),
            Err(_) => return Err("Нужен poppler (`pdftoppm` в PATH): Windows — poppler for windows, macOS — brew install poppler, Linux — poppler-utils.".into()),
        }
    } else {
        None
    };
    let source_path = rendered_pdf.as_deref().unwrap_or(path);
    let image = image::open(source_path).map_err(|e| format!("Формат не читается (не изображение?): {e}"))?;
    let (original_width, original_height) = image.dimensions();
    let size = std::fs::metadata(source_path).map(|m| m.len()).unwrap_or(0);
    if args.get("info").and_then(Value::as_bool) == Some(true) {
        return Ok(format!("image: {original_width}x{original_height}, orientation 1, {size} б"));
    }
    let mut current = image;
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        args.get("crop_x").and_then(Value::as_i64),
        args.get("crop_y").and_then(Value::as_i64),
        args.get("crop_w").and_then(Value::as_u64),
        args.get("crop_h").and_then(Value::as_u64),
    )
        && w > 0 && h > 0 {
            let x = x.max(0) as u32;
            let y = y.max(0) as u32;
            let width = (w as u32).min(original_width.saturating_sub(x));
            let height = (h as u32).min(original_height.saturating_sub(y));
            current = current.crop_imm(x, y, width, height);
        }
    let degrees = args.get("rotate").and_then(Value::as_i64).unwrap_or(0);
    if degrees.rem_euclid(360) != 0 {
        current = match degrees.rem_euclid(360) {
            90 => current.rotate90(),
            180 => current.rotate180(),
            270 => current.rotate270(),
            angle => rotate_nearest(&current, angle as f64),
        };
    }
    let (mut width, mut height) = current.dimensions();
    if let Some(max_width) = args.get("scale_down").and_then(Value::as_u64) {
        if max_width > 0 && width > max_width as u32 {
            let ratio = max_width as f64 / width as f64;
            width = max_width as u32;
            height = ((height as f64 * ratio).round() as u32).max(1);
            current = current.resize_exact(width, height, imageops::FilterType::Lanczos3);
        }
    } else if let Some(target_width) = args.get("width").and_then(Value::as_u64) {
        if target_width > 0 {
            let ratio = target_width as f64 / width as f64;
            width = target_width as u32;
            height = ((height as f64 * ratio).round() as u32).max(1);
            current = current.resize_exact(width, height, imageops::FilterType::Lanczos3);
        }
    } else if let Some(target_height) = args.get("height").and_then(Value::as_u64)
        && target_height > 0 {
            let ratio = target_height as f64 / height as f64;
            height = target_height as u32;
            width = ((width as f64 * ratio).round() as u32).max(1);
            current = current.resize_exact(width, height, imageops::FilterType::Lanczos3);
        }
    std::fs::create_dir_all(artifacts_dir).map_err(|e| e.to_string())?;
    let output = artifacts_dir.join(format!("image-{}.png", &sha256_hex(format!("{}:{width}x{height}:{degrees}", path.display()).as_bytes())[..8]));
    current.save(&output).map_err(|e| e.to_string())?;
    let (final_width, final_height) = current.dimensions();
    let mut note = format!("image: {original_width}x{original_height} → {final_width}x{final_height}");
    if degrees.rem_euclid(360) != 0 { note.push_str(&format!(", поворот {degrees}°")); }
    Ok(format!("{note}\n[image: {}]", output.display()))
}

fn rotate_nearest(image: &DynamicImage, degrees: f64) -> DynamicImage {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let radians = degrees.to_radians();
    let (sin, cos) = radians.sin_cos();
    let new_width = ((width as f64 * cos.abs() + height as f64 * sin.abs()).ceil() as u32).max(1);
    let new_height = ((width as f64 * sin.abs() + height as f64 * cos.abs()).ceil() as u32).max(1);
    let mut output = RgbaImage::from_pixel(new_width, new_height, Rgba([0, 0, 0, 0]));
    let cx = width as f64 / 2.0;
    let cy = height as f64 / 2.0;
    let ncx = new_width as f64 / 2.0;
    let ncy = new_height as f64 / 2.0;
    for y in 0..new_height {
        for x in 0..new_width {
            let dx = x as f64 - ncx;
            let dy = y as f64 - ncy;
            let sx = (dx * cos + dy * sin + cx).round() as i64;
            let sy = (-dx * sin + dy * cos + cy).round() as i64;
            if sx >= 0 && sy >= 0 && sx < width as i64 && sy < height as i64 {
                output.put_pixel(x, y, *rgba.get_pixel(sx as u32, sy as u32));
            }
        }
    }
    DynamicImage::ImageRgba8(output)
}

/// Cross-platform process termination for `process signal/kill_tree` by pid.
pub fn kill_pid(pid: u32) -> Result<(), String> {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).status().map_err(|e| e.to_string())?;
        if status.success() { Ok(()) } else { Err(format!("taskkill не смог остановить pid={pid}")) }
    }
    #[cfg(not(windows))]
    {
        let status = std::process::Command::new("kill").arg(pid.to_string()).status().map_err(|e| e.to_string())?;
        if status.success() { Ok(()) } else { Err(format!("kill не смог остановить pid={pid}")) }
    }
}

// ---------- learned skills ----------

pub fn learned_skills(data_dir: &Path, storage: &Storage, args: &Value) -> Result<String, String> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let dir = data_dir.join("config/learned-skills");
    let read_skill = |name: &str| -> Result<Value, String> {
        let raw = std::fs::read_to_string(dir.join(format!("{name}.json")))
            .map_err(|_| format!("Навык «{name}» не найден. Список: skill_learn list."))?;
        serde_json::from_str(&raw).map_err(|e| e.to_string())
    };
    let secrets: Vec<String> = {
        let mut stmt = storage.conn.prepare("SELECT value FROM secrets WHERE length(value) >= 6").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };
    let clean = |text: &str| -> Result<String, String> {
        let mut body = text.to_string();
        for secret in &secrets { body = body.replace(secret, "[секрет]"); }
        let lower = body.to_lowercase();
        if lower.contains("password=") || lower.contains("token=") || lower.contains("api_key=") {
            return Err("в теле найден похожий на секрет фрагмент; сохрани его через secret_save и убери из навыка".into());
        }
        Ok(body)
    };
    match action {
        "list" => {
            let mut items = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.path().file_stem().and_then(|s| s.to_str())
                        && let Ok(skill) = read_skill(name) {
                            items.push(format!("- {}: {}", skill["name"].as_str().unwrap_or(name), skill["description"].as_str().unwrap_or("")));
                        }
                }
            }
            items.sort();
            Ok(if items.is_empty() { "Выученных навыков нет.".into() } else { items.join("\n") })
        }
        "read" => {
            let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
            let skill = read_skill(name)?;
            Ok(format!("{}\n{}", skill["name"].as_str().unwrap_or(name), skill["body"].as_str().unwrap_or("")))
        }
        "save" => {
            let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
            if !Regex::new(r"^[a-z0-9][a-z0-9-]{1,63}$").unwrap().is_match(name) {
                return Err("name: строчные латинские буквы, цифры и дефис, 2–64 символа.".into());
            }
            let description = args.get("description").and_then(Value::as_str).ok_or("description обязателен")?;
            let body = args.get("body").and_then(Value::as_str).ok_or("body обязателен")?;
            if description.chars().count() > 200 { return Err("description: лимит 200 символов.".into()); }
            if body.chars().count() > 6_000 { return Err(format!("Тело {} символов, лимит 6000.", body.chars().count())); }
            let cleaned = clean(body)?;
            if let Ok(existing) = read_skill(name)
                && existing["body_hash"].as_str() != Some(&sha256_hex(existing["body"].as_str().unwrap_or("").as_bytes())) {
                    return Err(format!("Навык «{name}» правили руками. Перезапись запрещена; попроси пользователя решить."));
                }
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let now = now_iso8601();
            let created = read_skill(name).ok().and_then(|skill| skill["created"].as_str().map(str::to_string)).unwrap_or_else(|| now.clone());
            let skill = serde_json::json!({
                "name": name, "description": description, "created": created, "updated": now,
                "source": args.get("source_message_id").and_then(Value::as_str).unwrap_or("chat"),
                "body_hash": sha256_hex(cleaned.as_bytes()), "body": cleaned
            });
            std::fs::write(dir.join(format!("{name}.json")), serde_json::to_string_pretty(&skill).unwrap()).map_err(|e| e.to_string())?;
            Ok(format!("Навык сохранён: {name} (тело {} символов).", cleaned.chars().count()))
        }
        "patch" => {
            let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
            let old = args.get("old").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("old обязателен")?;
            let new = args.get("new").and_then(Value::as_str).ok_or("new обязателен")?;
            let mut skill = read_skill(name)?;
            let body = skill["body"].as_str().unwrap_or("");
            if skill["body_hash"].as_str() != Some(&sha256_hex(body.as_bytes())) {
                return Err(format!("Навык «{name}» правили руками. Patch запрещён: попроси пользователя."));
            }
            if !body.contains(old) { return Err("Точной цитаты для замены нет в теле. Patch меняет одну точную цитату, а не текст по смыслу.".into()); }
            let cleaned = clean(&body.replacen(old, new, 1))?;
            if cleaned.chars().count() > 6_000 { return Err("После замены тело длиннее 6000 символов.".into()); }
            skill["body"] = serde_json::json!(cleaned);
            skill["body_hash"] = serde_json::json!(sha256_hex(cleaned.as_bytes()));
            skill["updated"] = serde_json::json!(now_iso8601());
            std::fs::write(dir.join(format!("{name}.json")), serde_json::to_string_pretty(&skill).unwrap()).map_err(|e| e.to_string())?;
            Ok(format!("Навык {name} обновлён."))
        }
        other => Err(format!("action: save | patch | list | read (получено {other})")),
    }
}

// ---------- browser (portable HTTP session) ----------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BrowserTab {
    pub url: String,
    pub title: String,
    pub html: String,
    pub text: String,
    pub history: Vec<String>,
    pub history_index: usize,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct BrowserState {
    pub tabs: Vec<BrowserTab>,
    pub active: usize,
    #[serde(default)]
    pub cdp_active: Option<usize>,
}

impl BrowserState {
    pub async fn execute(&mut self, args: &Value) -> Result<String, String> {
        let data_dir = crate::storage::data_dir();
        self.execute_with_data_dir(args, &data_dir).await
    }

    pub async fn execute_with_data_dir(&mut self, args: &Value, data_dir: &Path) -> Result<String, String> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        if action.is_empty() {
            return Err("action обязателен".into());
        }
        let mut active = self.cdp_active;
        match crate::tools::browser_cdp::try_execute(args, &mut active, data_dir).await? {
            Some(output) => {
                self.cdp_active = active;
                return Ok(output);
            }
            None => self.cdp_active = active,
        }
        self.execute_http(args).await
    }

    async fn execute_http(&mut self, args: &Value) -> Result<String, String> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        match action {
            "goto" | "open" => {
                let url = args.get("url").and_then(Value::as_str).ok_or("url обязателен")?;
                let tab = fetch_tab(url).await?;
                if self.tabs.is_empty() { self.tabs.push(tab); self.active = 0; }
                else { self.tabs[self.active] = tab; }
                let current = &self.tabs[self.active];
                Ok(format!("{}\n{}", current.title, current.text.chars().take(1500).collect::<String>()))
            }
            "text" => {
                let tab = self.tabs.get(self.active).ok_or("нет открытой страницы; сначала goto")?;
                Ok(tab.text.clone())
            }
            "html" => {
                let tab = self.tabs.get(self.active).ok_or("нет открытой страницы; сначала goto")?;
                Ok(tab.html.clone())
            }
            "tabs" | "list" => {
                if self.tabs.is_empty() { return Ok("вкладок нет".into()); }
                Ok(self.tabs.iter().enumerate().map(|(index, tab)| format!("{}{} · {} · {}", if index == self.active { "* " } else { "  " }, index, tab.title, tab.url)).collect::<Vec<_>>().join("\n"))
            }
            "switch" => {
                let index = args.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if index >= self.tabs.len() { return Err("нет такой вкладки".into()); }
                self.active = index;
                Ok(format!("активна вкладка {index}: {}", self.tabs[index].url))
            }
            "back" | "forward" => {
                let tab = self.tabs.get_mut(self.active).ok_or("нет открытой страницы")?;
                let next = if action == "back" { tab.history_index.checked_sub(1) } else { Some(tab.history_index + 1).filter(|i| *i < tab.history.len()) };
                let Some(index) = next else { return Ok("история закончилась".into()) };
                let url = tab.history[index].clone();
                let fresh = fetch_tab(&url).await?;
                let mut history = tab.history.clone();
                history.truncate(index + 1);
                *tab = BrowserTab { history, history_index: index, ..fresh };
                Ok(format!("{}\n{}", tab.title, tab.url))
            }
            "reload" => {
                let url = self.tabs.get(self.active).ok_or("нет открытой страницы")?.url.clone();
                let fresh = fetch_tab(&url).await?;
                let tab = &mut self.tabs[self.active];
                let history = tab.history.clone();
                let index = tab.history_index;
                *tab = BrowserTab { history, history_index: index, ..fresh };
                Ok(format!("перезагружено: {url}"))
            }
            "click" => {
                let selector = args.get("selector").and_then(Value::as_str).ok_or("selector обязателен")?;
                let tab = self.tabs.get(self.active).ok_or("нет открытой страницы")?;
                let href_re = Regex::new(&format!(r#"(?i)<a[^>]+href="([^"]+)"[^>]*>[^<]*{}[^<]*</a>"#, regex::escape(selector))).map_err(|e| e.to_string())?;
                let href = match href_re.captures(&tab.html) {
                    Some(cap) => Some(cap[1].to_string()),
                    None => {
                        let pattern = format!("(?i)href=\"([^\"]*{}[^\"]*)\"", regex::escape(selector));
                        Regex::new(&pattern).ok()
                            .and_then(|re| re.captures(&tab.html))
                            .map(|cap| cap[1].to_string())
                    }
                };
                let Some(href) = href else {
                    return Err("HTTP-режим браузера не умеет DOM-клики: селектор не найден среди ссылок по тексту/href. Запусти Chromium с --remote-debugging-port=9222 --user-data-dir=<профиль> для CDP-режима.".into());
                };
                let next = resolve_url(&tab.url, &href);
                let fresh = fetch_tab(&next).await?;
                let tab = &mut self.tabs[self.active];
                let mut history = tab.history.clone();
                history.truncate(tab.history_index + 1);
                history.push(next.clone());
                let index = history.len().saturating_sub(1);
                *tab = BrowserTab { history, history_index: index, ..fresh };
                Ok(format!("{}\n{}", tab.title, tab.url))
            }
            "fill" => Err("fill требует CDP-браузера: запусти Chromium с --remote-debugging-port=9222 --user-data-dir=<профиль> и повтори. HTTP-режим поддерживает goto/open/text/html/tabs/switch/back/forward/reload/click по ссылкам/state.".into()),
            "screenshot" => Err("screenshot в браузере требует CDP-движка: запусти Chromium с --remote-debugging-port=9222 --user-data-dir=<профиль> и повтори; системный screenshot — отдельный инструмент.".into()),
            "wait" => {
                let ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(500).min(10_000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(format!("подождал {ms} мс"))
            }
            "eval" => Err("eval JavaScript требует CDP-браузера: запусти Chromium с --remote-debugging-port=9222 --user-data-dir=<профиль> и повтори.".into()),
            "network" => Err("network-лог требует CDP-браузера: запусти Chromium с --remote-debugging-port=9222 --user-data-dir=<профиль> и повтори.".into()),
            "state" => {
                let path = args.get("path").and_then(Value::as_str).map(PathBuf::from).ok_or("path обязателен")?;
                match args.get("mode").and_then(Value::as_str).unwrap_or("save") {
                    "save" => {
                        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                        std::fs::write(&path, serde_json::to_string(self).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                        Ok(format!("состояние браузера сохранено: {}", path.display()))
                    }
                    "load" => {
                        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                        *self = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                        Ok(format!("состояние загружено: вкладок {}", self.tabs.len()))
                    }
                    other => Err(format!("state mode: save | load (получено {other})")),
                }
            }
            other => Err(format!("browser: неизвестное действие {other}")),
        }
    }
}

async fn fetch_tab(url: &str) -> Result<BrowserTab, String> {
    let absolute = if url.contains("://") { url.to_string() } else { format!("https://{url}") };
    let response = reqwest::Client::builder().timeout(Duration::from_secs(30)).redirect(reqwest::redirect::Policy::limited(10))
        .build().map_err(|e| e.to_string())?
        .get(&absolute).header("User-Agent", "Mozilla/5.0 HARNESS-S-Tauri").send().await.map_err(|e| e.to_string())?;
    let final_url = response.url().to_string();
    let status = response.status();
    let html = response.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() { return Err(format!("HTTP {}: {}", status.as_u16(), final_url)); }
    let title = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap().captures(&html)
        .map(|cap| decode_entities(cap[1].trim())).unwrap_or_default();
    let text = html_to_text(&html);
    Ok(BrowserTab {
        url: final_url.clone(),
        title: if title.is_empty() { final_url } else { title },
        html,
        text,
        history: vec![absolute],
        history_index: 0,
    })
}

fn resolve_url(base: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") { return href.to_string(); }
    if href.starts_with("//") { return format!("https:{}", href); }
    let root = base.split("://").nth(1).map(|rest| rest.split('/').next().unwrap_or("")).unwrap_or("");
    let scheme = base.split("://").next().unwrap_or("https");
    if href.starts_with('/') { return format!("{scheme}://{root}{href}"); }
    let path = base.rsplit_once('/').map(|(dir, _)| dir).unwrap_or(base);
    format!("{path}/{href}")
}

pub(crate) fn html_to_text(html: &str) -> String {
    let without_scripts = Regex::new(r"(?is)<(script|style)[^>]*>.*?</(script|style)>").unwrap().replace_all(html, " ").to_string();
    let with_breaks = Regex::new(r"(?i)</(p|div|li|tr|h[1-6]|br)[^>]*>|<br\s*/?>").unwrap().replace_all(&without_scripts, "\n").to_string();
    let no_tags = Regex::new(r"<[^>]+>").unwrap().replace_all(&with_breaks, " ").to_string();
    let decoded = decode_entities(&no_tags);
    let normalized = Regex::new(r"[ \t]+").unwrap().replace_all(&decoded, " ").to_string();
    Regex::new(r"\n{3,}").unwrap().replace_all(&normalized, "\n\n").trim().to_string()
}
