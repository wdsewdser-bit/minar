//! report 工具附图：只读会话工作区内的图片文件，复制进 blob 存储，展示不依赖原文件之后的变化。
//! Report images: workspace-only image files copied into blob storage so later file edits do not change what was shown.
use harness_store::Store;
use harness_types::ToolImage;
use serde_json::Value;
use std::path::Path;

/// 防呆上限，不是产品限制 / A sanity guard, not a product limit.
pub const MAX_REPORT_IMAGES: usize = 32;
/// 单张上限 / Per-image size limit.
pub const MAX_REPORT_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// 解析 report 的 images 参数；缺省或 null 表示不附图 / Parse the optional images argument.
pub fn parse_report_image_paths(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else { return Ok(Vec::new()) };
    let items = value
        .as_array()
        .ok_or_else(|| "REPORT_IMAGES_INVALID: images must be an array of workspace image paths".to_owned())?;
    if items.len() > MAX_REPORT_IMAGES {
        return Err(format!(
            "REPORT_IMAGES_TOO_MANY: {} images given; a single report accepts at most {MAX_REPORT_IMAGES}",
            items.len()
        ));
    }
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "REPORT_IMAGES_INVALID: each image must be a non-empty path string".to_owned())
        })
        .collect()
}

/// 校验并复制图片进 blob 存储 / Validate each path and copy its bytes into the blob store.
pub fn load_report_images(workspace_root: &Path, store: &Store, paths: &[String]) -> Result<Vec<ToolImage>, String> {
    if paths.len() > MAX_REPORT_IMAGES {
        return Err(format!(
            "REPORT_IMAGES_TOO_MANY: {} images given; a single report accepts at most {MAX_REPORT_IMAGES}",
            paths.len()
        ));
    }
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let ext = Path::new(path).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg" | "webp" | "gif")) {
            return Err(format!("REPORT_IMAGE_NOT_IMAGE: '{path}' is not a png/jpg/webp/gif file"));
        }
        let resolved = crate::files::resolve_workspace_path(workspace_root, path)
            .map_err(|e| format!("REPORT_IMAGE_OUTSIDE_WORKSPACE: '{path}' must be a readable file inside the session workspace ({e})"))?
            .abs;
        let meta = std::fs::metadata(&resolved).map_err(|e| format!("REPORT_IMAGE_UNREADABLE: '{path}': {e}"))?;
        if !meta.is_file() {
            return Err(format!("REPORT_IMAGE_UNREADABLE: '{path}' is not a file"));
        }
        if meta.len() > MAX_REPORT_IMAGE_BYTES {
            return Err(format!(
                "REPORT_IMAGE_TOO_LARGE: '{path}' is {} bytes; each image may be at most 20 MiB",
                meta.len()
            ));
        }
        let bytes = std::fs::read(&resolved).map_err(|e| format!("REPORT_IMAGE_UNREADABLE: '{path}': {e}"))?;
        let Some((media_type, width, height)) = sniff_image(&bytes) else {
            return Err(format!("REPORT_IMAGE_NOT_IMAGE: '{path}' does not contain png/jpeg/webp/gif image data"));
        };
        let blob =
            store.put_blob(&bytes, media_type).map_err(|e| format!("REPORT_IMAGE_STORE_FAILED: '{path}': {e}"))?;
        out.push(ToolImage { blob, path: resolved.to_string_lossy().into_owned(), width, height });
    }
    Ok(out)
}

/// 按文件头识别类型与尺寸 / Detect media type and dimensions from the header bytes.
pub fn sniff_image(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    let dims = |w: u32, h: u32| (w > 0 && h > 0).then_some((w, h));
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        let (w, h) = crate::browser::image_dimensions(bytes)?;
        let mime = if bytes[0] == 0x89 { "image/png" } else { "image/jpeg" };
        return dims(w, h).map(|(w, h)| (mime, w, h));
    }
    if (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) && bytes.len() >= 10 {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return dims(w, h).map(|(w, h)| ("image/gif", w, h));
    }
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let (w, h) = match &bytes[12..16] {
            b"VP8 " => (
                (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32,
                (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32,
            ),
            b"VP8L" => {
                let b = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                ((b & 0x3fff) + 1, ((b >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (
                u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1,
                u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1,
            ),
            _ => return None,
        };
        return dims(w, h).map(|(w, h)| ("image/webp", w, h));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::{Store, StoreConfig};

    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89,
    ];

    fn setup() -> (tempfile::TempDir, std::path::PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Store::open(StoreConfig::new(dir.path().join("data"))).unwrap();
        (dir, ws, store)
    }

    #[test]
    fn copies_workspace_image_into_blob_store_independent_of_later_edits() {
        let (_d, ws, store) = setup();
        std::fs::write(ws.join("shot.png"), PNG).unwrap();
        let images = load_report_images(&ws, &store, &["shot.png".to_owned()]).unwrap();
        assert_eq!((images[0].width, images[0].height), (2, 3));
        assert_eq!(images[0].blob.media_type, "image/png");
        std::fs::write(ws.join("shot.png"), b"changed").unwrap();
        assert_eq!(store.get_blob(&images[0].blob.blake3).unwrap().unwrap(), PNG);
    }

    #[test]
    fn rejects_outside_workspace_non_image_too_many_and_too_large() {
        let (d, ws, store) = setup();
        std::fs::write(d.path().join("outside.png"), PNG).unwrap();
        let outside = d.path().join("outside.png").to_string_lossy().into_owned();
        for p in ["../outside.png".to_owned(), outside] {
            let e = load_report_images(&ws, &store, &[p]).unwrap_err();
            assert!(e.starts_with("REPORT_IMAGE_OUTSIDE_WORKSPACE"), "{e}");
        }
        std::fs::write(ws.join("notes.txt"), "x").unwrap();
        assert!(load_report_images(&ws, &store, &["notes.txt".into()])
            .unwrap_err()
            .starts_with("REPORT_IMAGE_NOT_IMAGE"));
        std::fs::write(ws.join("fake.png"), "not a png").unwrap();
        assert!(load_report_images(&ws, &store, &["fake.png".into()])
            .unwrap_err()
            .starts_with("REPORT_IMAGE_NOT_IMAGE"));
        let big = std::fs::File::create(ws.join("big.png")).unwrap();
        big.set_len(MAX_REPORT_IMAGE_BYTES + 1).unwrap();
        drop(big);
        assert!(load_report_images(&ws, &store, &["big.png".into()])
            .unwrap_err()
            .starts_with("REPORT_IMAGE_TOO_LARGE"));
        let many: Vec<Value> = (0..=MAX_REPORT_IMAGES).map(|i| serde_json::json!(format!("{i}.png"))).collect();
        let e = parse_report_image_paths(Some(&Value::Array(many))).unwrap_err();
        assert!(e.starts_with("REPORT_IMAGES_TOO_MANY") && e.contains("33"), "{e}");
        assert!(parse_report_image_paths(Some(&serde_json::json!("a.png")))
            .unwrap_err()
            .starts_with("REPORT_IMAGES_INVALID"));
        assert!(parse_report_image_paths(None).unwrap().is_empty());
        assert!(parse_report_image_paths(Some(&Value::Null)).unwrap().is_empty());
    }
}
