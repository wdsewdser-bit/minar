use super::w11_review_tests::{command, Fixture};
use super::*;
use harness_providers::ImageResolver;
fn png() -> Vec<u8> {
    let mut b = vec![137, 80, 78, 71, 13, 10, 26, 10];
    b.resize(24, 0);
    b[19] = 1;
    b[23] = 1;
    b
}
async fn wait(f: &Fixture, sid: &str, n: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(sid, "run.finished").len() < n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_delete_collects_admission_bodies_without_deleting_shared_content() {
    let f = Fixture::new();
    let a = f.create();
    let b = f.service.session_create(&f.admin, command("create-shared", json!({"workspace_id":"isolated"})))
        .unwrap()["session_id"].as_str().unwrap().to_owned();
    let text = "synthetic user body for cleanup ".repeat(1800);
    let attachment = f.service.store.put_attachment(&a, "att_delete", "sample.txt", "text/plain",
        b"synthetic attachment", auth::now_ms()).unwrap();
    for (sid, id, attachments) in [(&a, "attached-body", vec![attachment.id]), (&b, "same-body", vec![])] {
        f.service.turn_send(&f.admin, command(id, json!({
            "session_id":sid,"content":[{"type":"text","text":text}],"attachments":attachments,"skip_prefetch":true
        }))).await.unwrap();
        wait(&f, sid, 1).await;
    }
    let admission = |sid: &str| f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT json_extract(payload_json,'$.model_content_ref.blake3'),
                json_extract(payload_json,'$.display_content_ref.blake3'),
                (SELECT COUNT(*) FROM event_blob WHERE event_id=e.event_id)
         FROM event e WHERE stream_id=?1 AND type='input.enqueued'",
        [sid], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?))
    )?)).unwrap();
    let (model, display, links) = admission(&a);
    assert_ne!(model, display);
    assert_eq!(links, 2);
    assert_eq!(admission(&b), (display.clone(), display.clone(), 2));
    let model_file = f.service.store.root_dir().join("blobs").join(&model);
    let display_file = f.service.store.root_dir().join("blobs").join(&display);
    assert!(model_file.is_file() && display_file.is_file());
    let deleted = f.service.session_delete(&f.admin, command("delete-attached", json!({"session_id":a}))).await.unwrap();
    assert_eq!(deleted["deleted"], true);
    assert!(f.service.store.get_blob(&model).unwrap().is_none());
    assert!(!model_file.exists());
    assert!(f.service.store.get_blob(&display).unwrap().is_some());
    assert!(display_file.is_file());
    let remaining = f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM meta WHERE instr(key,?1)>0", [&a], |r| r.get::<_,i64>(0)
    )?)).unwrap();
    assert_eq!(remaining, 0);
    let deleted = f.service.session_delete(&f.admin, command("delete-shared", json!({"session_id":b}))).await.unwrap();
    assert_eq!(deleted["deleted"], true);
    assert!(f.service.store.get_blob(&display).unwrap().is_none());
    assert!(!display_file.exists());
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_only_turn_preserves_blocks_text_and_restart() {
    let f = Fixture::new();
    *f.model.caps.lock().unwrap() = Some(RequestCapabilities::native_api(3600));
    let sid = f.create();
    let bytes = png();
    let a = f
        .service
        .store
        .put_attachment(
            &sid,
            "att_a",
            "pixel.png",
            "image/png",
            &bytes,
            auth::now_ms(),
        )
        .unwrap();
    let response = f
        .service
        .turn_send(
            &f.admin,
            command(
                "image",
                json!({"session_id":sid,"content":[],"attachments":[a.id],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap();
    assert!(response["input_id"].is_string());
    wait(&f, &sid, 1).await;
    let requests = f.model.requests.lock().unwrap();
    let user = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap();
    assert!(user
        .blocks
        .iter()
        .any(|b| matches!(b,Block::Image{blob,..}if blob==&a.blob)));
    let id = user.id.clone();
    drop(requests);
    let event = f.events(&sid, "input.enqueued").pop().unwrap();
    assert_eq!(event["text"], "");
    assert_eq!(event["attachments"][0]["id"], a.id);
    assert_eq!(
        f.service
            .dispatcher
            .message_content(json!({"session_id":sid,"message_id":id}))
            .unwrap()["text"],
        ""
    );
    // Append another turn and revert it: the image in the retained turn must remain resolvable.
    f.service.turn_send(&f.admin,command("after-image",json!({"session_id":sid,"content":[{"type":"text","text":"next"}],"skip_prefetch":true}))).await.unwrap();
    wait(&f, &sid, 2).await;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "undo-next",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only"}),
            ),
        )
        .await
        .unwrap();
    let service = f.restart();
    let snap = service
        .ensure_session(&sid)
        .unwrap()
        .context_snapshot()
        .await
        .unwrap();
    let raw = serde_json::to_string(&snap).unwrap();
    assert!(raw.contains(&a.blob.blake3));
    let resolver = crate::image_resolver::StoreImageResolver(service.store.clone());
    assert_eq!(resolver.resolve(&a.blob).unwrap(), bytes);
    assert!(
        service
            .store
            .attachment(&sid, &a.id)
            .unwrap()
            .unwrap()
            .claimed
    );
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_session_refs_and_unsupported_vision_rejected_before_acceptance() {
    let f = Fixture::new();
    let sid = f.create();
    let a = f
        .service
        .store
        .put_attachment(&sid, "att_a", "p.png", "image/png", &png(), auth::now_ms())
        .unwrap();
    assert!(crate::attachments::resolve(
        &f.service.store,
        "other",
        &json!({"content":[],"attachments":[a.id]}),
        auth::now_ms()
    )
    .is_err());
    assert!(crate::attachments::resolve(
        &f.service.store,
        &sid,
        &json!({"content":[{"type":"image","blob":a.blob}]}),
        auth::now_ms()
    )
    .is_err());
    let err=f.service.turn_send(&f.admin,command("novision",json!({"session_id":sid,"content":[],"attachments":[a.id],"model_override":"test/plain-text-model","skip_prefetch":true}))).await.unwrap_err();
    assert!(err.message.contains("VISION_UNSUPPORTED"));
    assert!(f.events(&sid, "input.enqueued").is_empty());
    assert!(
        !f.service
            .store
            .attachment(&sid, &a.id)
            .unwrap()
            .unwrap()
            .claimed
    );
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_images_marked_skipped() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "agy".into(),
        base_url: "".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let a = f
        .service
        .store
        .put_attachment(&sid, "att_a", "p.png", "image/png", &png(), auth::now_ms())
        .unwrap();
    let (blocks, _) = crate::attachments::resolve(
        &f.service.store,
        &sid,
        &json!({"content":[],"attachments":[a.id]}),
        auth::now_ms(),
    )
    .unwrap();
    let h = f.service.ensure_session(&sid).unwrap();
    assert_eq!(
        crate::attachments::validate_model(&f.service, &h, &sid, None, None, &blocks)
            .await
            .unwrap(),
        "skipped"
    );
}
