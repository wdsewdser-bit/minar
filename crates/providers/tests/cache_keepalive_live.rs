//! Explicit opt-in paid acceptance: AGY Gemini 4 Hydrogen Low ONLY.
use harness_providers::{AgyBridge, AgyBridgeConfig};
use harness_types::{BackendEvent, ModelEvent};
use serde_json::json;
use tokio_util::sync::CancellationToken;
#[tokio::test]
#[ignore = "paid AGY acceptance; run explicitly"]
async fn agy_cache_keepalive_live() {
    let cwd = std::env::current_dir().unwrap();
    let root = cwd.join("../../review/cache-keepalive");
    std::fs::create_dir_all(&root).unwrap();
    let session = format!(
        "harness-cache-live-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let model = "gemini-4-hydrogen-low";
    let b = AgyBridge::new(AgyBridgeConfig {
        auto_register_mcp: false,
        mcp_config_path: None,
        turn_timeout: std::time::Duration::from_secs(90),
        ..Default::default()
    });
    let system=vec![format!("Cache timing acceptance. Do not call tools. Reply only OK.\n{}",(0..700).map(|i|format!("Stable line {i}: amber birch cobalt delta elm fern granite hazel indigo juniper.\n")).collect::<String>())];
    async fn drain(
        mut s: harness_providers::BackendStream,
    ) -> Result<Option<harness_types::TokenUsage>, harness_types::ProviderError> {
        let mut usage = None;
        while let Some(e) = std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await {
            if let BackendEvent::Model(ModelEvent::Usage { usage: u }) = e? {
                usage = Some(u);
            }
        }
        Ok(usage)
    }
    let first = drain(
        b.run_turn(
            &session,
            &session,
            model,
            cwd.to_string_lossy().into_owned(),
            system.clone(),
            "Acceptance baseline. Reply OK; do not use tools.",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    )
    .await;
    let mut report = json!({"model":model,"first":format!("{first:?}"),"conversation":b.session_conversation_id(&session)});
    if first.is_ok() {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        let probe = b
            .cache_keepalive(
                session.clone(),
                model.into(),
                cwd.to_string_lossy().into_owned(),
                system.clone(),
                None,
                CancellationToken::new(),
            )
            .await;
        report["probe"] = json!(format!("{probe:?}"));
        let next = drain(
            b.run_turn(
                &session,
                &session,
                model,
                cwd.to_string_lossy().into_owned(),
                system,
                "Next real turn. Reply OK; do not use tools.",
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        report["next"] = json!(format!("{next:?}"));
    }
    std::fs::write(
        root.join("agy-live.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("{report}");
    b.close_session(&session);
}
