use harness_store::{Store, StoreConfig};
use harness_tools::{CancelToken, ToolGateway, ToolsError};
use harness_types::HarnessFeatures;
use serde_json::json;

/// The absolute path without the \\?\ prefix of Windows.
fn dunce(path: &std::path::Path) -> std::path::PathBuf {
    let path = std::fs::canonicalize(path).unwrap();
    path.to_str().and_then(|p| p.strip_prefix(r"\\?\")).map_or(path.clone(), Into::into)
}

#[test]
fn gif_and_webp_files_open_as_images_whatever_their_name_says() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(d.path().join("data"))).unwrap();
    let root = d.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let mut gateway = ToolGateway::new(&root, store, HarnessFeatures::ultra_saver());
    let gif = &b"GIF89a\x02\x01\x03\0"[..];
    let webp = &b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a\x02\x01\x03\0"[..];
    for (name, media_type, bytes) in
        [("a.gif", "image/gif", gif), ("a.webp", "image/webp", webp), ("saved-as.png", "image/webp", webp)]
    {
        std::fs::write(root.join(name), bytes).unwrap();
        let (value, images) = gateway.call_tool_with_images("read", json!({ "path": name }), None).unwrap();
        assert_eq!(value["media_type"], media_type, "{name}");
        assert_eq!(images.len(), 1, "{name}");
        assert_eq!((images[0].width, images[0].height), (258, 3), "{name}");
    }
}

#[test]
fn png_read_uses_typed_result_and_workspace_boundary() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(d.path().join("data"))).unwrap();
    let root = d.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    png.resize(24, 0);
    png[19] = 10;
    png[23] = 20;
    std::fs::write(root.join("picture.png"), &png).unwrap();
    std::fs::write(root.join("fake.png"), br#"{"blob":{"blake3":"fake"}}"#).unwrap();
    let mut gateway = ToolGateway::new(&root, store.clone(), HarnessFeatures::ultra_saver());
    let (value, images) = gateway.call_tool_with_images("read", json!({"path":"picture.png"}), None).unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!((images[0].width, images[0].height), (10, 20));
    assert_eq!(value["path"], "picture.png", "relative, like the read of a text file");
    assert_eq!(std::path::Path::new(&images[0].path), dunce(&root.join("picture.png")));
    assert_eq!(store.get_blob(&images[0].blob.blake3).unwrap().unwrap(), png);
    assert!(!value.to_string().contains("base64"));
    let gone = gateway.call_tool_with_images("read", json!({"path":"gone.png"}), None).unwrap_err();
    assert_eq!(gone.to_string(), "file not found: gone.png");
    let (_, fake) = gateway.call_tool_with_images("read", json!({"path":"fake.png"}), None).unwrap();
    assert!(fake.is_empty());
    std::fs::write(d.path().join("outside.png"), &png).unwrap();
    assert!(gateway.call_tool_with_images("read", json!({"path":"../outside.png"}), None).is_err());
    let cancel = CancelToken::new();
    cancel.cancel();
    let late = gateway.call_tool_with_images("read", json!({"path":"picture.png"}), Some(cancel));
    assert!(matches!(late, Err(ToolsError::Cancelled(_))), "{late:?}");
}
