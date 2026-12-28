//! Report images: workspace-only image files copied into blob storage so later file edits do not change what was shown.
use crate::images::sniff_image;
use harness_store::Store;
use harness_types::ToolImage;
use serde_json::Value;
use std::path::Path;

/// A sanity guard, not a product limit.
pub(crate) const MAX_REPORT_IMAGES: usize = 32;
/// Per-image size limit.
pub(crate) const MAX_REPORT_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Parse the optional images argument.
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

/// Validate each path of a report, see [`parse_report_image_paths`], and copy its bytes into the blob store.
pub fn load_report_images(workspace_root: &Path, store: &Store, paths: &[String]) -> Result<Vec<ToolImage>, String> {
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
        out.push(ToolImage { blob, path: resolved.to_string_lossy().into_owned(), width, height, drawn: None });
    }
    Ok(out)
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
    fn a_file_that_cannot_be_shown_is_refused_with_its_reason() {
        let (dir, ws, store) = setup();
        let outside = dir.path().join("outside.png");
        std::fs::write(&outside, PNG).unwrap();
        std::fs::write(ws.join("notes.txt"), PNG).unwrap();
        std::fs::write(ws.join("fake.png"), "not a png").unwrap();
        std::fs::create_dir(ws.join("folder.png")).unwrap();
        std::fs::File::create(ws.join("big.png")).unwrap().set_len(MAX_REPORT_IMAGE_BYTES + 1).unwrap();
        for (path, reason) in [
            ("../outside.png", "REPORT_IMAGE_OUTSIDE_WORKSPACE"),
            (outside.to_str().unwrap(), "REPORT_IMAGE_OUTSIDE_WORKSPACE"),
            ("notes.txt", "REPORT_IMAGE_NOT_IMAGE: 'notes.txt' is not a png/jpg/webp/gif file"),
            ("fake.png", "REPORT_IMAGE_NOT_IMAGE: 'fake.png' does not contain"),
            ("gone.png", "REPORT_IMAGE_UNREADABLE: 'gone.png': "),
            ("folder.png", "REPORT_IMAGE_UNREADABLE: 'folder.png' is not a file"),
            ("big.png", "REPORT_IMAGE_TOO_LARGE: 'big.png' is 20971521 bytes"),
        ] {
            let error = load_report_images(&ws, &store, &[path.to_owned()]).unwrap_err();
            assert!(error.starts_with(reason), "{error}");
        }
    }

    #[test]
    fn the_images_of_a_report_are_a_short_list_of_paths() {
        use serde_json::json;
        for (images, reason) in [
            (json!("a.png"), "REPORT_IMAGES_INVALID: images must be an array"),
            (json!(["a.png", " "]), "REPORT_IMAGES_INVALID: each image must be a non-empty path"),
            (json!(["a.png", 1]), "REPORT_IMAGES_INVALID: each image must be a non-empty path"),
            (json!(vec!["a.png"; MAX_REPORT_IMAGES + 1]), "REPORT_IMAGES_TOO_MANY: 33 images given"),
        ] {
            let error = parse_report_image_paths(Some(&images)).unwrap_err();
            assert!(error.starts_with(reason), "{error}");
        }
        assert_eq!(parse_report_image_paths(Some(&json!([" a.png ", "b c.png"]))).unwrap(), ["a.png", "b c.png"]);
        assert!(parse_report_image_paths(None).unwrap().is_empty());
        assert!(parse_report_image_paths(Some(&Value::Null)).unwrap().is_empty());
    }
}
