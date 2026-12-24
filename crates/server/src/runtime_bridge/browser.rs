//! Browser policy is session/domain scoped, shared by classic and synchronous run_code routes.
use super::*;
use harness_tools::browser::BrowserSession;
use permissions::{ApprovalPolicy, Gate};
use tool_dispatch::{card_output, failed, CallResult, ToolCall};

pub(super) fn validate_feature_change(before: bool, after: &HarnessFeatures) -> Result<()> {
    if before != after.enable_browser {
        return Err(Error::rpc(
            -32602,
            "Browser tool availability is fixed at session creation; create a new session to change it",
        ));
    }
    Ok(())
}

async fn approve(
    browser: &BrowserSession,
    permissions: &PermissionManager,
    session: &str,
    call: &str,
    policy: ApprovalPolicy,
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
    policy: ApprovalPolicy,
    args: &Value,
    cancel: &CancellationToken,
    keeper: Option<(&keeper_run_code::KeeperCallback<'_>, &SessionRunCodeHost)>,
) -> std::result::Result<(), ToolsError> {
    if !browser.enabled() {
        return Err(ToolsError::CapabilityUnsupported("browser disabled for this session".into()));
    }
    let domains = browser.unapproved(args).map_err(ToolsError::InvalidArgument)?;
    for domain in domains {
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("browser cancelled".into()));
        }
        let action = format!("browser:{domain}");
        let gate = if keeper.is_some_and(|(k, _)| k.resuming_approval(&action)) {
            Gate::Ask
        } else {
            policy.gate(false, || permissions.has_always_rule(session, &action))
        };
        if gate == Gate::Deny {
            return Err(ToolsError::PermissionDenied(format!("Browser domain not approved: {domain}")));
        }
        if gate == Gate::Ask {
            let decision = if let Some((k, host)) = keeper {
                k.permission(host, &action, json!([domain]), json!({"domain":domain,"tool":"browser"}), cancel, None)
                    .await?
            } else {
                let (id, rx, deadline) = permissions
                    .open_request(session, call, &action, json!([domain]), json!({"domain":domain,"tool":"browser"}))
                    .await
                    .map_err(|e| ToolsError::PermissionDenied(e.to_string()))?;
                permissions
                    .await_decision(&id, rx, deadline, cancel, None)
                    .await
                    .map_err(|_| ToolsError::Cancelled("browser permission cancelled".into()))?
            };
            if decision == PermissionDecisionKind::Reject {
                return Err(ToolsError::PermissionDenied(format!("Browser domain rejected: {domain}")));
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
    keeper: Option<&keeper_run_code::KeeperCallback<'_>>,
) -> std::result::Result<Value, ToolsError> {
    let ac = host.async_cancel.child_token();
    let c = cancel.unwrap_or_default();
    let cancel_async = ac.clone();
    let hook = c.register_abort_hook(move || cancel_async.cancel());
    let _guard = RpcCancelHookGuard { cancel: Some(c.clone()), hook_id: hook };
    let policy = ApprovalPolicy::from(host.policy.lock().expect("policy").as_str());
    host.tokio_handle.block_on(approve_with_keeper(
        &host.browser,
        &host.permissions,
        &host.permission_session,
        &host.call_id,
        policy,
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
    result.map(|result| {
        host.images.extend(result.images);
        result.value
    })
}

/// The browser as a tool of the model itself, not of a script.
pub(super) async fn execute(call: &ToolCall) -> CallResult {
    let (runner, cancel) = (&call.runner, &call.cancel);
    let policy = ApprovalPolicy::from(call.policy.as_str());
    let session = runner.permission_session();
    approve(&runner.browser, &runner.permissions, session, call.id.as_str(), policy, &call.input, cancel)
        .await
        .map_err(|error| finish(call, failed(error.to_string())))?;
    let hint = call.soft_gate(true)?;
    let token = call.cancel_token(false);
    let (browser, store, args) = (runner.browser.clone(), runner.store.clone(), call.input.clone());
    let worker_token = token.clone();
    let work = tokio::task::spawn_blocking(move || browser.call_with_images(args, Some(store), Some(worker_token)));
    let result = match call.join(&token, work).await {
        Ok(done) => ToolExecResult {
            images: done.images,
            is_error: !done.value["error"].is_null(),
            ..ToolExecResult::ok_readonly(done.value.to_string())
        },
        Err(error) => failed(error.to_string()),
    };
    let mut result = finish(call, result);
    result.output = runner.behavior_gate_postprocess_classic(&call.features, 0, hint.as_ref(), None, result.output);
    Ok(result)
}

/// Closes the card with the result.
fn finish(call: &ToolCall, result: ToolExecResult) -> ToolExecResult {
    let (state, display) = if result.is_error {
        ("failed", tool_display::build_tool_error_display(&call.name, &result.output))
    } else {
        ("completed", tool_display::build_tool_display(&call.name, &Value::String(result.output.clone())))
    };
    let (shown, cut) = card_output(&result.output);
    call.card(state, json!({"output": shown, "output_truncated": cut, "display": display}));
    result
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
        let service = harness_tools::browser::BrowserService::new(dir.path().join("profile"), Duration::from_secs(1));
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
                ApprovalPolicy::Ask,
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
            .reply(&f.admin, event["permission_id"].as_str().unwrap(), PermissionDecisionKind::Once)
            .unwrap();
        task.await.unwrap().unwrap();
        approve(
            &browser,
            &f.service.permissions,
            &sid,
            "second",
            ApprovalPolicy::Ask,
            &json!({"steps":[{"action":"open","url":"https://example.test/two"},{"action":"click","element":"e1"}]}),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(f.events(&sid, "permission.requested").len(), 1);
        let denied = approve(
            &browser,
            &f.service.permissions,
            &sid,
            "third",
            ApprovalPolicy::DenyUnapproved,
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
            ApprovalPolicy::AutoApprove,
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
        let service = harness_tools::browser::BrowserService::new(dir.path().join("profile"), Duration::from_secs(60));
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
        let result = tokio::time::timeout(Duration::from_secs(15), task).await.unwrap().unwrap().unwrap();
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
