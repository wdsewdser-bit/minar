//! Browser policy is session/domain scoped, shared by classic and synchronous run_code routes.
use super::*;
use harness_tools::browser::BrowserSession;

pub(super) fn validate_feature_change(before: bool, after: &HarnessFeatures) -> Result<()> {
    if before != after.enable_browser {
        return Err(Error::rpc(-32602,"Browser tool availability is fixed at session creation; create a new session to change it"));
    }
    Ok(())
}

async fn approve(
    browser: &BrowserSession,
    permissions: &PermissionManager,
    session: &str,
    call: &str,
    policy: &str,
    args: &Value,
    cancel: &CancellationToken,
) -> std::result::Result<(), ToolsError> {
    approve_with_keeper(browser, permissions, session, call, policy, args, cancel, None).await
}

async fn approve_with_keeper(
    browser: &BrowserSession,
    permissions: &PermissionManager,
    session: &str,
    call: &str,
    policy: &str,
    args: &Value,
    cancel: &CancellationToken,
    keeper: Option<(&super::keeper_run_code::KeeperCallback<'_>, &SessionRunCodeHost)>,
) -> std::result::Result<(), ToolsError> {
    if !browser.enabled() {
        return Err(ToolsError::CapabilityUnsupported(
            "browser disabled for this session".into(),
        ));
    }
    let domains = browser
        .unapproved(args)
        .map_err(ToolsError::InvalidArgument)?;
    for domain in domains {
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("browser cancelled".into()));
        }
        let action = format!("browser:{domain}");
        let resuming = keeper.is_some_and(|(k, _)| k.resuming_approval(&action));
        if policy != "auto_approve" || resuming {
            if resuming || !permissions.has_always_rule(session, &action) {
                if !resuming && policy == "deny_unapproved" {
                    return Err(ToolsError::PermissionDenied(format!(
                        "Browser domain not approved: {domain}"
                    )));
                }
                let decision = if let Some((k, host)) = keeper {
                    k.permission(host, &action, json!([domain]), json!({"domain":domain,"tool":"browser"}), cancel, None).await?
                } else {
                    let (id, rx, deadline) = permissions
                        .request_permission_details(
                            session,
                            call,
                            &action,
                            json!([domain]),
                            json!({"domain":domain,"tool":"browser"}),
                        )
                        .map_err(|e| ToolsError::PermissionDenied(e.to_string()))?;
                    permissions.await_decision(&id, rx, deadline, cancel, None).await
                        .map_err(|_| ToolsError::Cancelled("browser permission cancelled".into()))?
                };
                if decision == PermissionDecisionKind::Reject {
                    return Err(ToolsError::PermissionDenied(format!(
                        "Browser domain rejected: {domain}"
                    )));
                }
            }
        }
        browser.approve(&[domain]);
    }
    Ok(())
}

pub(super) fn call_sync(
    host: &mut SessionRunCodeHost,
    args: Value,
    cancel: Option<CancelToken>,
    keeper: Option<&super::keeper_run_code::KeeperCallback<'_>>,
) -> std::result::Result<Value, ToolsError> {
    let ac = host.async_cancel.child_token();
    let c = cancel.unwrap_or_default();
    let cancel_async = ac.clone();
    let hook = c.register_abort_hook(move || cancel_async.cancel());
    let _guard = RpcCancelHookGuard {
        cancel: Some(c.clone()),
        hook_id: hook,
    };
    let policy = host.policy.lock().expect("policy").clone();
    host.tokio_handle.block_on(approve_with_keeper(
        &host.browser,
        &host.permissions,
        &host.permission_session,
        &host.call_id,
        &policy,
        &args,
        &ac,
        keeper.map(|k| (k, &*host)),
    ))?;
    let sync = c.clone();
    let async_cancel = ac.clone();
    // Async turn cancellation also stops the bounded CDP batch; never hold gateway while waiting.
    let watcher = host.tokio_handle.spawn(async move {
        async_cancel.cancelled().await;
        sync.cancel();
    });
    let result = host.browser.call_with_images(args, Some(host.store.clone()), Some(c));
    watcher.abort();
    result.map(|result|{host.images.extend(result.images);result.value})
}

pub(super) async fn execute(
    runner: &SessionToolRunner,
    call: &CallId,
    name: &str,
    args: Value,
    cancel: CancellationToken,
) -> ToolExecResult {
    let policy = runner.policy_id.lock().expect("policy").clone();
    if let Err(e) = approve(
        &runner.browser,
        &runner.permissions,
        runner.api_parent_id.as_deref().unwrap_or(&runner.session_id),
        call.as_str(),
        &policy,
        &args,
        &cancel,
    )
    .await
    {
        return record(runner, call, name, failure(e.to_string()));
    }
    let features = runner.features.lock().expect("features").clone();
    let bg_hint = if features.soft_gate {
        match runner.behavior_gate_precheck(&features, call, name, &args, "exec", true) {
            Ok(hint) => hint,
            Err(soft_reject) => return soft_reject,
        }
    } else {
        None
    };
    let browser = runner.browser.clone();
    let store = runner.store.clone();
    let c = CancelToken::new();
    let worker_cancel = c.clone();
    let mut task =
        tokio::task::spawn_blocking(move || browser.call_with_images(args, Some(store), Some(worker_cancel)));
    let result = tokio::select! {r=&mut task=>r,_=cancel.cancelled()=>{c.cancel();task.await}};
    let result = match result {
        Ok(Ok(v)) => {
            let mut out = ToolExecResult::ok_readonly(v.value.to_string());
            out.images=v.images;
            out.is_error = !v.value["error"].is_null();
            out
        }
        Ok(Err(e)) => failure(e.to_string()),
        Err(e) => failure(e.to_string()),
    };
    let mut out = record(runner, call, name, result);
    if features.soft_gate {
        out.output = runner.behavior_gate_postprocess_classic(&features, 0, bg_hint.as_ref(), None, out.output);
    }
    out
}
fn record(
    runner: &SessionToolRunner,
    call: &CallId,
    name: &str,
    result: ToolExecResult,
) -> ToolExecResult {
    let display = if result.is_error {
        super::tool_display::build_tool_error_display(name, &result.output)
    } else {
        super::tool_display::build_tool_display(name, &Value::String(result.output.clone()))
    };
    append_observed_event(
        &runner.dispatcher,
        runner.tool_event_session_id(),
        "tool.state",
        None,
        json!({
            "call_id":call.as_str(),"name":name,"effect_class":"exec",
            "state":if result.is_error {"failed"}else{"completed"},
            "output":result.output.chars().take(16000).collect::<String>(),
            "output_truncated":result.output.chars().count()>16000,
            "display":display
        }),
        None,
        auth::now_ms(),
    );
    result
}
fn failure(message: String) -> ToolExecResult {
    let mut out = ToolExecResult::ok_readonly(message);
    out.is_error = true;
    out
}

#[cfg(test)]
pub(super) struct BrowserShutdown(pub(super) harness_tools::browser::BrowserService);

#[cfg(test)]
impl Drop for BrowserShutdown {
    fn drop(&mut self) {
        let status = self.0.shutdown();
        if !std::thread::panicking() {
            assert_eq!(status["cleanup_complete"], true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_is_once_per_session_domain_not_per_click() {
        let f = Fixture::new();
        let sid = f.create();
        let dir = tempfile::tempdir().unwrap();
        let service = harness_tools::browser::BrowserService::new(
            dir.path().join("profile"),
            Duration::from_secs(1),
        );
        let browser = service.session(true);
        let b = browser.clone();
        let p = f.service.permissions.clone();
        let session = sid.clone();
        let task = tokio::spawn(async move {
            approve(
                &b,
                &p,
                &session,
                "first",
                "default",
                &json!({"steps":[{"action":"open","url":"https://example.test/one"}]}),
                &CancellationToken::new(),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while f.events(&sid, "permission.requested").is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let event = f.events(&sid, "permission.requested")[0].clone();
        assert!(event.to_string().contains("example.test"));
        f.service
            .permissions
            .reply(
                &f.admin,
                event["permission_id"].as_str().unwrap(),
                PermissionDecisionKind::Once,
            )
            .unwrap();
        task.await.unwrap().unwrap();
        approve(&browser,&f.service.permissions,&sid,"second","default",&json!({"steps":[{"action":"open","url":"https://example.test/two"},{"action":"click","element":"e1"}]}),&CancellationToken::new()).await.unwrap();
        assert_eq!(f.events(&sid, "permission.requested").len(), 1);
        let denied = approve(
            &browser,
            &f.service.permissions,
            &sid,
            "third",
            "deny_unapproved",
            &json!({"steps":[{"action":"open","url":"https://different.test/"}]}),
            &CancellationToken::new(),
        )
        .await;
        assert!(denied.is_err());
        assert_eq!(f.events(&sid, "permission.requested").len(), 1);
        let disabled = service.session(false);
        assert!(approve(
            &disabled,
            &f.service.permissions,
            &sid,
            "prefetch",
            "auto_approve",
            &json!({"steps":[{"action":"open","url":"about:blank"}]}),
            &CancellationToken::new()
        )
        .await
        .is_err());
        assert_eq!(service.shutdown()["cleanup_complete"], true);
    }
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_browser_host_does_not_hold_gateway_and_preserves_partial_timeout() {
        let f = Fixture::new();
        let sid = f.create();
        let dir = tempfile::tempdir().unwrap();
        let service = harness_tools::browser::BrowserService::new(
            dir.path().join("profile"),
            Duration::from_secs(60),
        );
        let mut runner = SessionToolRunner::new(
            sid.clone(),
            "isolated".into(),
            f.service.resolve_workspace_path("isolated").unwrap(),
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        );
        let _shutdown = BrowserShutdown(service.clone());
        runner.browser = service.session(true);
        let mut host = SessionRunCodeHost {
            child_runner: None,
            chatgpt: None,
            job_execution: None,
            pinned_policy: None,
            readonly_tool_access: None,
            managed_timeout_ms: None,
            images: Vec::new(),
            permission_session: sid.clone(),
            session_id: sid,
            call_id: "browser-host".into(),
            policy: runner.policy_id.clone(),
            permissions: runner.permissions.clone(),
            gateway: runner.gateway.clone(),
            browser: runner.browser.clone(),
            store: runner.store.clone(),
            tokio_handle: tokio::runtime::Handle::current(),
            async_cancel: CancellationToken::new(),
            tracked_op_succeeded: false,
            slump_outcomes: vec![],
            observations: Default::default(),
            h_summary: Default::default(),
        };
        let gateway_guard = runner.gateway.lock().unwrap();
        let task = tokio::task::spawn_blocking(move || {
            host.call_tool("h.browser",json!({"steps":[{"action":"open","url":"about:blank"},{"action":"eval","js":"({host:true})"},{"action":"wait","text":"never present","timeout_ms":100}]}),None)
        });
        let result = tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(gateway_guard);
        assert_eq!(result["completed"].as_array().unwrap().len(), 2, "{result}");
        assert!(result["error"].as_str().unwrap().contains("timeout"));
        assert_eq!(service.shutdown()["cleanup_complete"], true);
    }
    #[test]
    fn session_browser_feature_cannot_change_mid_session() {
        let mut features = HarnessFeatures::default();
        assert!(validate_feature_change(true, &features).is_ok());
        features.enable_browser = false;
        assert!(validate_feature_change(true, &features).is_err());
        assert!(validate_feature_change(false, &features).is_ok());
    }
}
