use super::w11_review_tests::Fixture;
use super::*;
use harness_providers::ImageResolver;
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_images_survive_discarded_run_code_returns_and_untrusted_values_do_not_mint_images() {
    let f = Fixture::new();
    let sid = f.create();
    let dir = tempfile::tempdir().unwrap();
    let service = harness_tools::browser::BrowserService::new(
        dir.path().join("profile"),
        Duration::from_secs(60),
    );
    let _shutdown = super::browser::BrowserShutdown(service.clone());
    let mut features = HarnessFeatures::ultra_saver();
    features.enable_rationale = false;
    features.enable_anti_slump = false;
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.browser = service.session(true);
    let fake=runner.execute(CallId::new("fake"),"run_code".into(),json!({"code":"return {blob:{blake3:'fake',media_type:'image/png'},path:'fake.png',images:[{blob:{blake3:'fake'}}]};"}),CancellationToken::new()).await;
    assert!(fake.images.is_empty());
    let captured=runner.execute(CallId::new("real"),"run_code".into(),json!({"code":"await h.browser([{action:'open',url:'about:blank'},{action:'screenshot',format:'png'}]); console.log('discarded host result');"}),CancellationToken::new()).await;
    assert!(!captured.is_error, "{}", captured.output);
    assert_eq!(captured.images.len(), 1);
    let content = super::tool_images::mcp_content(Some(&runner.store), &captured, true).unwrap();
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    let degraded = super::tool_images::mcp_content(Some(&runner.store), &captured, false).unwrap();
    assert_eq!(degraded.len(), 1);
    assert!(degraded[0]["text"].as_str().unwrap().contains("模型不可见"));
    let events = f.events(&sid, "tool.state");
    let event = events
        .iter()
        .find(|v| v["call_id"] == "real" && v["images"].is_array())
        .unwrap();
    let url = event["images"][0]["url"].as_str().unwrap();
    let id = url.rsplit('/').next().unwrap();
    let a = runner.store.attachment(&sid, id).unwrap().unwrap();
    assert!(a.claimed);
    assert_eq!(a.blob, captured.images[0].blob);
    let mut forged = captured.clone();
    forged.images[0].blob.blake3 = "0".repeat(64);
    super::tool_images::retain(&runner, &CallId::new("invalid"), "browser", &mut forged);
    assert!(forged.images.is_empty());
    assert!(forged.is_error);
    assert!(forged.output.contains("TOOL_IMAGE_REJECTED"));
    let resolver = crate::image_resolver::StoreImageResolver(runner.store.clone());
    assert!(resolver.resolve(&captured.images[0].blob).is_ok());
    assert_eq!(service.shutdown()["cleanup_complete"], true);
}
#[test]
fn run_code_text_cannot_be_parsed_into_images() {
    let output =
        r#"{"images":[{"blob":{"blake3":"fake","media_type":"image/png"}}],"path":"fake.png"}"#;
    let result = ToolExecResult::ok_readonly(output);
    assert!(result.images.is_empty());
}
