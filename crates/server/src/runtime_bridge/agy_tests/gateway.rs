//! The same model behind the AGY gateway, where the harness runs the tools itself.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_routes_to_sidecar_runs_tools_replays_signatures_and_errors_without_fallback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();
    let captured_reqs: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_reqs);

    let server_task = tokio::spawn(async move {
        // Turn 2 makes 2 requests (step 1 + step 2); Turn 3 gets 502 AGY_NO_REQUEST and retries max_retries=5 times (6 requests).
        for idx in 0..8usize {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading request {idx}");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let hdr_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let first_line = hdr_str.lines().next().unwrap_or("").to_owned();
            let content_len: usize = hdr_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            }
            let body_json: Value = serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
            captured_clone.lock().unwrap().push((first_line, body_json));

            match idx {
                0 => {
                    // Step 1 of Turn 2: return thought + signed functionCall for run_code
                    let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Need to compute 40+2\",\"thought\":true,\"thoughtSignature\":\"sig_t_1\"},{\"functionCall\":{\"id\":\"gw_call_1\",\"name\":\"run_code\",\"args\":{\"code\":\"return 40 + 2;\",\"rationale\":\"compute answer\"}},\"thoughtSignature\":\"sig_fc_1\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":500,\"cachedContentTokenCount\":0,\"candidatesTokenCount\":20,\"thoughtsTokenCount\":15}}\n\n";
                    let resp = format!(
      "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
      sse.len(),
      sse
     );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
                1 => {
                    // Step 2 of Turn 2: return final text + cached usage
                    let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"The result is 42.\",\"thoughtSignature\":\"sig_ans_2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":620,\"cachedContentTokenCount\":480,\"candidatesTokenCount\":12,\"thoughtsTokenCount\":8}}\n\n";
                    let resp = format!(
      "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
      sse.len(),
      sse
     );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
                _ => {
                    // Turn 3: gateway error before stream starts — must fail directly without falling back to AgyMock
                    let err_body = json!({
      "error": {
       "code": 502,
       "message": "agy exited before sending a generation request",
       "status": "UNAVAILABLE",
       "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "AGY_NO_REQUEST", "domain": "harness.agy-gateway"}]
      }
     }).to_string();
                    let resp = format!(
      "HTTP/1.1 502 Bad Gateway\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
      err_body.len(),
      err_body
     );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        }
    });

    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
  .session_update(
   &f.admin,
   command(
    "switch-agy-gw",
    json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"explicit_model": "agy/gemini-4-hydrogen-low", "thinking": "low"}}),
   ),
  )
  .await
  .unwrap();

    // 1) Default agy_gateway=false: hits native AgyMock, gateway receives 0 requests
    mock.push(vec![agy_init_line("conv-gw0"), agy_result_line("conv-gw0", "native ok")], Duration::ZERO);
    f.service
  .turn_send(&f.admin, command("turn-gw-off", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "hello native"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded");
    assert_eq!(captured_reqs.lock().unwrap().len(), 0);
    let native_calls_before = mock.calls.lock().unwrap().len();
    assert_eq!(native_calls_before, 1);

    // 2) Enable agy_gateway=true: routes through Gemini sidecar, executes run_code, replays signatures
    f.service
        .features_set(
            &f.admin,
            command("enable-gw", json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}})),
        )
        .await
        .unwrap();
    f.service
  .turn_send(&f.admin, command("turn-gw-on", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "compute 40+2"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded", "{:?}", f.events(&sid, "run.finished"));
    assert_eq!(
        mock.calls.lock().unwrap().len(),
        native_calls_before,
        "native AGY must not be called when agy_gateway=true"
    );

    {
        let reqs = captured_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].0.starts_with("POST /v1beta/models/gemini-4-hydrogen:streamGenerateContent?alt=sse "));
        assert_eq!(reqs[0].1.pointer("/generationConfig/thinkingConfig/thinkingLevel"), Some(&json!("LOW")));
        assert!(reqs[0].1.get("maxOutputTokens").is_none());
        let decls = reqs[0].1.pointer("/tools/0/functionDeclarations").and_then(Value::as_array).unwrap();
        assert!(decls.iter().any(|d| d["name"] == "run_code"));

        // Verify Step 2 replayed exact thoughtSignature & functionResponse with matching id + name
        let step2_contents = reqs[1].1["contents"].as_array().unwrap();
        let model_turn = step2_contents
            .iter()
            .find(|c| {
                c["role"] == "model"
                    && c["parts"].as_array().is_some_and(|p| p.iter().any(|x| x.get("functionCall").is_some()))
            })
            .expect("replayed signed model turn");
        assert_eq!(model_turn["parts"][0]["thoughtSignature"], "sig_t_1");
        assert_eq!(model_turn["parts"][1]["thoughtSignature"], "sig_fc_1");
        assert_eq!(model_turn["parts"][1]["functionCall"]["id"], "gw_call_1");
        let fr_turn = step2_contents
            .iter()
            .find(|c| {
                c["role"] == "user"
                    && c["parts"].as_array().is_some_and(|p| p.iter().any(|x| x.get("functionResponse").is_some()))
            })
            .expect("pure functionResponse user turn");
        assert_eq!(fr_turn["role"], "user");
        let fr_parts = fr_turn["parts"].as_array().unwrap();
        assert!(
            fr_parts.iter().all(|p| p.get("functionResponse").is_some()),
            "Gemini 4 requires functionResponse turn to remain unmixed with text parts: {fr_parts:?}"
        );
        assert_eq!(fr_parts[0]["functionResponse"]["id"], "gw_call_1");
        assert_eq!(fr_parts[0]["functionResponse"]["name"], "run_code");
    }

    // 3) Gateway error with agy_gateway=true: fails directly, NO silent fallback to native AgyMock
    mock.push(vec![agy_init_line("conv-never"), agy_result_line("conv-never", "should not run")], Duration::ZERO);
    f.service
  .turn_send(&f.admin, command("turn-gw-err", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "trigger error"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let third_finish = &f.events(&sid, "run.finished")[2];
    assert_eq!(third_finish["status"], "failed", "{third_finish:?}");
    assert!(third_finish["reason"].as_str().unwrap_or("").contains("AGY_NO_REQUEST"), "{third_finish:?}");
    assert_eq!(mock.calls.lock().unwrap().len(), native_calls_before, "gateway error must not fall back to native AGY");

    server_task.await.unwrap();
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_mid_session_switch_both_directions_and_pins_route_during_turn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();

    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
  .session_update(
   &f.admin,
   command(
    "switch-agy-sw",
    json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"explicit_model": "agy/gemini-4-hydrogen-low", "thinking": "low"}}),
   ),
  )
  .await
  .unwrap();

    // Turn 1 (agy_gateway=false): native AGY establishes conv-pre-switch
    mock.push(
        vec![agy_init_line("conv-pre-switch"), agy_result_line("conv-pre-switch", "legacy native answer")],
        Duration::ZERO,
    );
    f.service
  .turn_send(&f.admin, command("sw-t1", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "first question on native"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-pre-switch"));

    // Flip agy_gateway: off -> on
    f.service
        .features_set(
            &f.admin,
            command("sw-on", json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}})),
        )
        .await
        .unwrap();

    let store_for_mid_flip = f.service.store.clone();
    let sid_for_mid_flip = sid.clone();
    let gw_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let gw_reqs_clone = Arc::clone(&gw_reqs);

    let server_task = tokio::spawn(async move {
        for step_idx in 0..2usize {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let hdr_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let content_len: usize = hdr_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            }
            let body_json: Value = serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
            gw_reqs_clone.lock().unwrap().push(body_json);

            if step_idx == 0 {
                // Mid-turn flip: change session features_json in DB to agy_gateway=false BEFORE Step 2 of the same turn!
                let sid_db = sid_for_mid_flip.clone();
                store_for_mid_flip
                    .write_with(move |tx, _| {
                        let mut feat = HarnessFeatures::default();
                        feat.agy_gateway = false;
                        let raw = serde_json::to_string(&feat)?;
                        tx.execute("UPDATE session SET features_json=?1 WHERE id=?2", (&raw, &sid_db))?;
                        Ok(())
                    })
                    .unwrap();

                let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"sw_call_1\",\"name\":\"run_code\",\"args\":{\"code\":\"return 7 * 6;\",\"rationale\":\"compute product of seven and six\"}},\"thoughtSignature\":\"sig_sw_1\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":300,\"cachedContentTokenCount\":0,\"candidatesTokenCount\":10,\"thoughtsTokenCount\":5}}\n\n";
                let resp = format!(
     "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
     sse.len(),
     sse
    );
                sock.write_all(resp.as_bytes()).await.unwrap();
            } else {
                let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Gateway computed 42\",\"thoughtSignature\":\"sig_sw_2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":380,\"cachedContentTokenCount\":260,\"candidatesTokenCount\":8,\"thoughtsTokenCount\":4}}\n\n";
                let resp = format!(
     "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
     sse.len(),
     sse
    );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        }
    });

    // Turn 2: starts with agy_gateway=true; mid-turn DB flip must NOT divert Step 2 to AgyMock!
    f.service
  .turn_send(&f.admin, command("sw-t2", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "multiply 7 and 6 on gateway"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    assert_eq!(
        mock.calls.lock().unwrap().len(),
        1,
        "Step 2 must stay pinned on agy_gateway despite mid-turn flag flip"
    );

    {
        let reqs = gw_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        // Pre-switch Turn 1 assistant text is present as plain text, while Turn 2 Step 1 signed call is replayed verbatim on Step 2
        let step2_contents = reqs[1]["contents"].as_array().unwrap();
        assert_eq!(step2_contents[1]["role"], "model");
        assert_eq!(step2_contents[1]["parts"][0]["text"], "legacy native answer");
        let gw_model_turn = &step2_contents[3];
        assert_eq!(gw_model_turn["parts"][0]["thoughtSignature"], "sig_sw_1");
        assert_eq!(step2_contents[4]["parts"][0]["functionResponse"]["id"], "sw_call_1");
    }
    assert!(
        f.events(&sid, "provider.warning")
            .iter()
            .any(|w| w["code"] == "AGY_ROUTE_SWITCH" && w["direction"] == "off_to_on"),
        "expected off_to_on AGY_ROUTE_SWITCH warning"
    );

    // Turn 3 (on -> off: agy_gateway is now false): must NOT resume conv-pre-switch, and must prepend gateway summary!
    mock.push(
        vec![agy_init_line("conv-fresh-after-gw"), agy_result_line("conv-fresh-after-gw", "back on native ok")],
        Duration::ZERO,
    );
    f.service
  .turn_send(&f.admin, command("sw-t3", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "continue on native cli"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[2]["status"], "succeeded");

    let t3_argv = mock.last_argv();
    assert!(
        !t3_argv.contains("conv-pre-switch"),
        "on->off switch must open a fresh CLI conversation instead of resuming stale conv-pre-switch: {t3_argv}"
    );
    let t3_stdin_raw = mock.stdin.lock().unwrap().last().cloned().unwrap_or_default();
    let t3_stdin_json: Value = serde_json::from_str(t3_stdin_raw.trim()).expect("valid agy stdin json");
    let t3_prompt = t3_stdin_json["message"]["content"].as_str().unwrap_or_default();
    assert!(
        t3_prompt.starts_with("[AGY Gateway Route-Switch Summary]"),
        "expected gateway summary prefix in first native prompt: {t3_prompt}"
    );
    assert!(t3_prompt.contains("Gateway computed 42"), "expected gateway assistant answer in summary: {t3_prompt}");
    assert!(t3_prompt.ends_with("continue on native cli"), "expected current user prompt after summary: {t3_prompt}");
    assert!(
        f.events(&sid, "provider.warning")
            .iter()
            .any(|w| w["code"] == "AGY_ROUTE_SWITCH" && w["direction"] == "on_to_off"),
        "expected on_to_off AGY_ROUTE_SWITCH warning"
    );
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-fresh-after-gw"));

    server_task.await.unwrap();
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_native_gets_the_turns_another_backend_answered() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    let mut prompts = Vec::new();
    for (n, (model, text, answer)) in [
        ("test/one", "the codeword is PINEAPPLE", "API_ANSWER_1"),
        ("agy/gemini-4-hydrogen-low", "first question for agy", "AGY_ANSWER_1"),
        ("test/one", "the codeword is now MANGO", "API_ANSWER_2"),
        ("agy/gemini-4-hydrogen-low", "second question for agy", "AGY_ANSWER_2"),
    ]
    .into_iter()
    .enumerate()
    {
        f.service
            .session_update(
                &f.admin,
                command(
                    &format!("agy-use-{n}"),
                    json!({"session_id": sid, "expected_seq": f.seq(&sid),
    "patch": {"explicit_model": model, "thinking": "low"}}),
                ),
            )
            .await
            .unwrap();
        let native = model.starts_with("agy/");
        if native {
            mock.push(vec![agy_init_line("conv-switch"), agy_result_line("conv-switch", answer)], Duration::ZERO);
        } else {
            f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: answer.into() }]);
        }
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("agy-send-{n}"),
                    json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() <= n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.events(&sid, "run.finished")[n]["status"], "succeeded");
        if native {
            let raw = mock.stdin.lock().unwrap().last().cloned().unwrap_or_default();
            let stdin: Value = serde_json::from_str(raw.trim()).expect("valid agy stdin json");
            prompts.push(stdin["message"]["content"].as_str().unwrap_or_default().to_owned());
        }
    }
    // A new conversation gets the whole history; a resumed one only what it missed.
    assert!(
        prompts[0].contains("User: the codeword is PINEAPPLE") && prompts[0].contains("Assistant: API_ANSWER_1"),
        "{prompts:?}"
    );
    assert!(prompts[0].ends_with("first question for agy"), "{prompts:?}");
    assert!(mock.last_argv().contains("conv-switch"), "the native conversation is kept: {}", mock.last_argv());
    assert!(
        prompts[1].contains("User: the codeword is now MANGO") && prompts[1].contains("Assistant: API_ANSWER_2"),
        "{prompts:?}"
    );
    assert!(!prompts[1].contains("PINEAPPLE"), "{prompts:?}");
    assert!(prompts[1].ends_with("second question for agy"), "{prompts:?}");
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_prefetch_uses_parent_session_flag_with_isolated_classifier_id() {
    use harness_runtime::prefetch::{HotFile, PrefetchDecision, PrefetchPrompt};
    use harness_runtime::tier_router::ResolvedModelTarget;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();

    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));

    let sid = f.create();
    f.service
        .features_set(
            &f.admin,
            command(
                "pf-gw-on",
                json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true, "enable_prefetch": true}}),
            ),
        )
        .await
        .unwrap();

    let gw_hit = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gw_hit_clone = Arc::clone(&gw_hit);
    let server_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        gw_hit_clone.fetch_add(1, Ordering::SeqCst);
        let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"{\\\"action\\\":\\\"pass\\\"}\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":80,\"candidatesTokenCount\":5}}\n\n";
        let resp = format!(
   "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
   sse.len(),
   sse
  );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let pf = ProviderPrefetchModel {
        registry: Arc::clone(&f.service.registry),
        session_id: sid.clone(),
        workspace_root: f._dir.path().to_path_buf(),
        timings: Default::default(),
        tool_runner: None,
    };
    let prompt = PrefetchPrompt {
        user_text: "inspect src/lib.rs with enough tokens to run classifier".to_owned(),
        hot_files: vec![HotFile { path: "src/lib.rs".to_owned(), current_blob_hash: "a".repeat(64) }],
        ledger_and_notes: String::new(),
        recent_text_turns: Vec::new(),
        recent_tool_outputs: Vec::new(),
        target: ResolvedModelTarget {
            tier: Tier::Low,
            provider_id: ProviderId::new("agy"),
            model_id: "gemini-4-hydrogen-low".to_owned(),
            alias: Some("agy/gemini-4-hydrogen-low".to_owned()),
            thinking: ThinkingLevel::Off,
        },
    };

    let decision = pf.decide_low(prompt).await.expect("prefetch decide_low");
    assert!(matches!(decision, PrefetchDecision::Pass), "{decision:?}");
    assert_eq!(
        gw_hit.load(Ordering::SeqCst),
        1,
        "prefetch must route through agy_gateway when parent session enabled it"
    );
    assert_eq!(
        mock.calls.lock().unwrap().len(),
        0,
        "native AgyMock must not be invoked by prefetch when agy_gateway=true"
    );
    // Verify main session cache_keepalive map was NOT polluted by the temporary *-prefetch-* session_id
    assert!(!f.service.registry.cache_keepalive.native.lock().unwrap().contains_key(&sid));

    server_task.await.unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_agy_gateway_propagates_to_existing_sessions_and_step_one_boundary() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, Arc::clone(&mock));
    let sid = create_agy_session(&f).await;

    // Default: machine and session agy_gateway are both false.
    assert!(!f.service.registry.session_agy_gateway_enabled(&sid));
    let handle = f.service.ensure_session(&sid).unwrap();
    let img_blocks =
        vec![Block::Image { blob: harness_types::BlobRef::from_bytes(b"png", "image/png"), alt_text: None }];
    assert_eq!(
        crate::attachments::validate_model(&f.service, &handle, &sid, None, None, &img_blocks).await.unwrap(),
        "skipped"
    );

    // Enable agy_gateway globally at machine scope: existing session immediately inherits it.
    f.service
        .features_set(
            &f.admin,
            command("enable-machine-agy-gw", json!({"scope":"machine","patch":{"agy_gateway":true}})),
        )
        .await
        .unwrap();
    assert!(
        f.service.registry.session_agy_gateway_enabled(&sid),
        "existing session must inherit global machine agy_gateway=true"
    );
    assert_eq!(
        crate::attachments::validate_model(&f.service, &handle, &sid, None, None, &img_blocks).await.unwrap(),
        "sent",
        "images must be sent (not skipped) once global agy_gateway is enabled"
    );

    // Even before step 1 pins run_live_states, input_boundary must already be Api.
    let backend = SessionBackend {
        registry: Arc::clone(&f.service.registry),
        session_id: sid.clone(),
        provider: Mutex::new("agy".to_owned()),
        api_child: None,
        observations: Default::default(),
    };
    assert_eq!(
        backend.input_boundary(&SessionId::new(&sid), &ProviderId::new("agy"), &RunId::new("unpinned-step-1")),
        harness_runtime::InputBoundary::Api
    );

    // Disabling agy_gateway globally clears existing sessions back to native.
    f.service
        .features_set(
            &f.admin,
            command("disable-machine-agy-gw", json!({"scope":"machine","patch":{"agy_gateway":false}})),
        )
        .await
        .unwrap();
    assert!(!f.service.registry.session_agy_gateway_enabled(&sid));
    assert_eq!(
        backend.input_boundary(&SessionId::new(&sid), &ProviderId::new("agy"), &RunId::new("unpinned-step-2")),
        harness_runtime::InputBoundary::NextTurn
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_context_new_opens_a_window_like_other_native_apis() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        let call = |id: &str, name: &str, args: Value| json!({"functionCall":{"id":id,"name":name,"args":args},"thoughtSignature":"sig"});
        let turns = [
            vec![
                call(
                    "l1",
                    "ledger_append",
                    json!({"task_id":"t","title":"Task","status":"in_progress","text":"Did part one","next_step":"Do part two"}),
                ),
                call("c1", "context", json!({"action":"new"})),
            ],
            vec![json!({"text":"gateway-done"})],
        ];
        for parts in turns {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let body = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if let Ok(body) = serde_json::from_slice::<Value>(&buf[pos + 4..]) {
                        break body;
                    }
                }
            };
            seen.lock().unwrap().push(body);
            let sse = format!(
                "data: {}\n\n",
                json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":"STOP"}],
    "usageMetadata":{"promptTokenCount":500,"candidatesTokenCount":20}})
            );
            let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}", sse.len());
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    let f = Fixture::new();
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        Arc::new(AgyMock::new()),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
        .session_update(
            &f.admin,
            command(
                "gw-model",
                json!({"session_id": sid, "expected_seq": f.seq(&sid),
  "patch": {"explicit_model": "agy/gemini-4-hydrogen-low", "thinking": "low"}}),
            ),
        )
        .await
        .unwrap();
    f.service
        .features_set(
            &f.admin,
            command("gw-on", json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}})),
        )
        .await
        .unwrap();
    f.service
        .turn_send(
            &f.admin,
            command(
                "gw-window",
                json!({"session_id": sid, "skip_prefetch": true,
  "content": [{"type": "text", "text": "GATEWAY_WINDOW_TASK"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded", "{:?}", f.events(&sid, "run.finished"));
    assert_eq!(f.events(&sid, "context.activated").iter().filter(|e| e["reason"] == "skeletal_handoff").count(), 1);
    {
        let requests = captured.lock().unwrap();
        let first = requests[0].to_string();
        assert!(first.contains("request a fresh one"), "{first}");
        let second = requests[1].to_string();
        assert!(second.contains("[Harness context handoff: continue the current task]"), "{second}");
    }
    server.await.unwrap();
    bridge.shutdown(Duration::from_secs(1)).await;
}
