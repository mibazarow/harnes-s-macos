//! Chat attachments: files, folders and images dropped into the composer.
//! Ported from the Swift `ChatAttachment` / `ChatStore.buildHistory` behavior.
//!
//! Files are referenced by path and read when the turn is sent. Text bodies are
//! wrapped as untrusted content (R70) and capped at 20 000 characters; images are
//! sent to the provider as `image_url` parts; folders and other files add path
//! markers to the user text.

use crate::safety::UntrustedContent;
use base64::Engine as _;
use image::imageops::FilterType;
use image::GenericImageView;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

pub const MAX_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;
pub const TEXT_PREVIEW_CHARS: usize = 20_000;
const TEXT_READ_BYTES: u64 = 80_000;
const DEFAULT_PREVIEW_SIDE: u32 = 900;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub name: String,
    pub path: String,
    /// `image`, `text`, `folder` or `other`.
    pub kind: String,
    #[serde(default)]
    pub byte_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedTurn {
    pub suffix: String,
    pub images: Vec<Vec<u8>>,
}

fn image_extensions() -> &'static [&'static str] {
    &["png", "jpg", "jpeg", "gif", "heic", "webp", "tiff", "bmp"]
}

fn text_extensions() -> &'static [&'static str] {
    &[
        "txt", "md", "swift", "js", "ts", "tsx", "jsx", "json", "yml", "yaml",
        "py", "rb", "go", "rs", "c", "h", "cpp", "hpp", "css", "html", "xml",
        "sh", "zsh", "sql", "toml", "ini", "cfg", "log", "csv",
    ]
}

fn classify(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_lowercase();
    if image_extensions().contains(&ext.as_str()) {
        "image"
    } else if text_extensions().contains(&ext.as_str()) {
        "text"
    } else {
        "other"
    }
}

fn display_name(path: &Path, raw: &str) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(raw)
        .to_string()
}

/// Builds the attachment descriptor for a dropped path. Rejects missing paths
/// and files over 64 MB before they ever reach the model.
pub fn inspect(path: &str) -> Result<Attachment, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("пустой путь".into());
    }
    let path = Path::new(trimmed);
    let meta = fs::metadata(path)
        .map_err(|error| format!("не удалось прочитать {}: {error}", path.display()))?;
    let name = display_name(path, trimmed);
    let (kind, byte_count) = if meta.is_dir() {
        ("folder", 0)
    } else if meta.is_file() {
        if meta.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!("{name}: файл больше 64 МБ — не прикладываю"));
        }
        (classify(path), meta.len())
    } else {
        return Err(format!("{name}: это не файл и не папка"));
    };
    Ok(Attachment {
        name,
        path: path.to_string_lossy().into_owned(),
        kind: kind.into(),
        byte_count,
    })
}

/// Parses persisted attachment metadata; older rows return an empty list.
pub fn parse_list(raw: Option<&str>) -> Vec<Attachment> {
    raw.and_then(|value| serde_json::from_str::<Vec<Attachment>>(value).ok())
        .unwrap_or_default()
}

/// Compact markers replayed in history for attachments from earlier turns.
pub fn reference_suffix(attachments: &[Attachment]) -> String {
    let mut out = String::new();
    for attachment in attachments {
        match attachment.kind.as_str() {
            "image" => out.push_str(&format!("\n[изображение: {}]", attachment.name)),
            "folder" => out.push_str(&format!("\n[папка: {}]", attachment.path)),
            "text" => out.push_str(&format!("\n[файл: {} — {}]", attachment.name, attachment.path)),
            _ => out.push_str(&format!("\n[приложен файл: {}]", attachment.path)),
        }
    }
    out
}

pub fn reference_suffix_from_json(raw: Option<&str>) -> String {
    let attachments = parse_list(raw);
    if attachments.is_empty() {
        String::new()
    } else {
        reference_suffix(&attachments)
    }
}

fn read_limited(path: &Path, name: &str) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path)
        .map_err(|error| format!("не удалось прочитать {name}: {error}"))?;
    if meta.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!("{name}: файл больше 64 МБ — не прикладываю"));
    }
    fs::read(path).map_err(|error| format!("не удалось прочитать {name}: {error}"))
}

/// Reads the dropped files for one turn: text bodies wrapped as untrusted data,
/// folder/file markers appended as plain text, image bytes collected for vision.
pub fn prepare_turn(attachments: &[Attachment]) -> Result<PreparedTurn, String> {
    let mut prepared = PreparedTurn::default();
    for attachment in attachments {
        let path = Path::new(&attachment.path);
        match attachment.kind.as_str() {
            "image" => {
                let bytes = read_limited(path, &attachment.name)?;
                if bytes.is_empty() {
                    return Err(format!("{}: пустое изображение", attachment.name));
                }
                prepared.images.push(bytes);
            }
            "text" => {
                let file = File::open(path)
                    .map_err(|error| format!("не удалось открыть {}: {error}", attachment.name))?;
                let mut buffer = Vec::new();
                file.take(TEXT_READ_BYTES)
                    .read_to_end(&mut buffer)
                    .map_err(|error| format!("не удалось прочитать {}: {error}", attachment.name))?;
                let text = String::from_utf8_lossy(&buffer);
                let body: String = text.chars().take(TEXT_PREVIEW_CHARS).collect();
                prepared.suffix.push_str("\n\n");
                prepared.suffix.push_str(&UntrustedContent::wrap(
                    &body,
                    &format!("file {} {}", attachment.name, attachment.path),
                ));
            }
            "folder" => {
                if !path.is_dir() {
                    return Err(format!("папка не найдена: {}", attachment.path));
                }
                prepared.suffix.push_str(&format!("\n\n[папка: {}]", attachment.path));
            }
            _ => {
                if !path.is_file() {
                    return Err(format!("файл не найден: {}", attachment.path));
                }
                prepared.suffix
                    .push_str(&format!("\n\n[приложен файл: {}]", attachment.path));
            }
        }
    }
    Ok(prepared)
}

fn flatten_on_white(image: image::DynamicImage) -> image::RgbImage {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb = image::RgbImage::new(width, height);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = pixel[3] as u16;
        let blend = |channel: u8| -> u8 {
            (((channel as u16 * alpha) + (255 * (255 - alpha))) / 255) as u8
        };
        rgb.put_pixel(
            x,
            y,
            image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
        );
    }
    rgb
}

/// Returns a compact JPEG data URL for an image on disk. The original stays
/// untouched; this is only what the chat and composer thumbnails show.
pub fn preview_data_url(path: &str, max_side: Option<u32>) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("пустой путь".into());
    }
    let path = Path::new(trimmed);
    if !path.is_file() {
        return Err("файл не найден".into());
    }
    let image = image::open(path).map_err(|error| format!("формат не читается: {error}"))?;
    let side = max_side.unwrap_or(DEFAULT_PREVIEW_SIDE).clamp(32, 2048);
    let (width, height) = image.dimensions();
    let resized = if width > side || height > side {
        image.resize(side, side, FilterType::Lanczos3)
    } else {
        image
    };
    let rgb = flatten_on_white(resized);
    let mut buffer = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 82);
    encoder
        .encode_image(&image::DynamicImage::ImageRgb8(rgb))
        .map_err(|error| format!("не удалось собрать предпросмотр: {error}"))?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buffer)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_classifies_files_folders_and_images() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.md");
        fs::write(&text, "hello").unwrap();
        let folder = dir.path().join("project");
        fs::create_dir(&folder).unwrap();
        let other = dir.path().join("archive.bin");
        fs::write(&other, [1u8, 2, 3]).unwrap();

        let text_info = inspect(text.to_str().unwrap()).unwrap();
        assert_eq!(text_info.kind, "text");
        assert_eq!(text_info.name, "notes.md");
        assert_eq!(text_info.byte_count, 5);

        let folder_info = inspect(folder.to_str().unwrap()).unwrap();
        assert_eq!(folder_info.kind, "folder");
        assert_eq!(folder_info.byte_count, 0);

        let other_info = inspect(other.to_str().unwrap()).unwrap();
        assert_eq!(other_info.kind, "other");

        assert!(inspect(&dir.path().join("missing").to_string_lossy()).is_err());
        assert!(inspect("   ").is_err());
    }

    #[test]
    fn attachment_metadata_uses_camel_case_json() {
        let value = serde_json::to_value(Attachment {
            name: "a.png".into(),
            path: "/tmp/a.png".into(),
            kind: "image".into(),
            byte_count: 12,
        })
        .unwrap();
        assert_eq!(value["byteCount"], 12);
        let parsed: Attachment = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.name, "a.png");
        assert_eq!(parse_list(Some("not json")).len(), 0);
        assert_eq!(parse_list(None).len(), 0);
    }

    #[test]
    fn prepare_turn_wraps_text_and_marks_folders_files_and_images() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("data.txt");
        fs::write(&text, "line one\nline two").unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let other = dir.path().join("blob.dat");
        fs::write(&other, [9u8, 8]).unwrap();
        let image_path = dir.path().join("pic.png");
        image::RgbImage::from_pixel(4, 3, image::Rgb([10, 20, 30]))
            .save(&image_path)
            .unwrap();

        let attachments = vec![
            inspect(text.to_str().unwrap()).unwrap(),
            inspect(folder.to_str().unwrap()).unwrap(),
            inspect(other.to_str().unwrap()).unwrap(),
            inspect(image_path.to_str().unwrap()).unwrap(),
        ];
        let prepared = prepare_turn(&attachments).unwrap();
        assert!(prepared.suffix.contains("<untrusted_tool_result source=\"file data.txt"));
        assert!(prepared.suffix.contains("line one\nline two"));
        assert!(prepared.suffix.contains(&format!("[папка: {}]", folder.display())));
        assert!(prepared.suffix.contains(&format!("[приложен файл: {}]", other.display())));
        assert_eq!(prepared.images.len(), 1);

        let references = reference_suffix(&attachments);
        assert!(references.contains("[файл: data.txt"));
        assert!(references.contains("[изображение: pic.png]"));
        assert!(references.contains(&format!("[папка: {}]", folder.display())));

        let missing = Attachment {
            name: "gone.png".into(),
            path: dir.path().join("gone.png").to_string_lossy().into_owned(),
            kind: "image".into(),
            byte_count: 1,
        };
        assert!(prepare_turn(&[missing]).is_err());
    }

    #[test]
    fn preview_returns_small_jpeg_data_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        image::RgbaImage::from_pixel(1200, 400, image::Rgba([200, 30, 10, 128]))
            .save(&path)
            .unwrap();
        let url = preview_data_url(path.to_str().unwrap(), Some(200)).unwrap();
        let encoded = url.strip_prefix("data:image/jpeg;base64,").expect("jpeg data url");
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.dimensions(), (200, 67));
        assert!(preview_data_url(&dir.path().join("none.png").to_string_lossy(), None).is_err());
    }
}
