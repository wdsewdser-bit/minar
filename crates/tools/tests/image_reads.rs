use harness_store::{Store, StoreConfig};
use harness_tools::ToolGateway;
use harness_types::HarnessFeatures;
use serde_json::json;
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
    let (value, images) = gateway
        .call_tool_with_images("read", json!({"path":"picture.png"}), None)
        .unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!((images[0].width, images[0].height), (10, 20));
    assert_eq!(
        store.get_blob(&images[0].blob.blake3).unwrap().unwrap(),
        png
    );
    assert!(!value.to_string().contains("base64"));
    let (_, fake) = gateway
        .call_tool_with_images("read", json!({"path":"fake.png"}), None)
        .unwrap();
    assert!(fake.is_empty());
    std::fs::write(d.path().join("outside.png"), &png).unwrap();
    assert!(gateway
        .call_tool_with_images("read", json!({"path":"../outside.png"}), None)
        .is_err());
}
