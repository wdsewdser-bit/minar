//! Browser policy is session/domain scoped, shared by classic and synchronous run_code routes.
use super::*;
use harness_tools::browser::BrowserSession;
use permissions::{ApprovalPolicy, Gate, MovedApproval, OpenApproval};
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

/// What a card asks for, followed by the domain.
const DOMAIN_ACTION: &str = "browser:";

/// Who needs a domain. It decides what becomes of an open question in a hot switch.
enum Asker<'a> {
    /// The model itself: the call moves to the next process together with its question.
    Model,
    /// A script that runs in this process and ends with it.
    Script,
    /// A script that the keeper runs. Its checkpoint keeps the question.
    KeeperScript(&'a keeper_run_code::KeeperCallback<'a>, &'a SessionRunCodeHost),
}

/// Asks for every domain that the call opens and the user has not allowed yet, one after the other.
async fn approve(
    browser: &BrowserSession,
    permissions: &PermissionManager,
    session: &str,
    call: &str,
    policy: ApprovalPolicy,
    args: &Value,
    cancel: &CancellationToken,
    asker: Asker<'_>,
) -> std::result::Result<(), ToolsError> {
    if !browser.enabled() {
        return Err(ToolsError::CapabilityUnsupported("browser disabled for this session".into()));
    }
    let domains = browser.unapproved(args).map_err(ToolsError::InvalidArgument)?;
    for domain in domains {
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("browser cancelled".into()));
        }
        let action = format!("{DOMAIN_ACTION}{domain}");
        let gate = if matches!(asker, Asker::KeeperScript(keeper, _) if keeper.resuming_approval(&action)) {
            Gate::Ask
        } else {
            policy.gate(false, || permissions.has_always_rule(session, &action))
        };
        match gate {
            Gate::Allow => browser.approve(&[domain]),
            Gate::Deny => return Err(ToolsError::PermissionDenied(format!("Browser domain not approved: {domain}"))),
            Gate::Ask => {
                let (resources, preview) = (json!([domain]), json!({"domain":domain,"tool":"browser"}));
                let decision = if let Asker::KeeperScript(keeper, host) = asker {
                    keeper.permission(host, &action, resources, preview, cancel, None).await?
                } else {
                    let movable = matches!(asker, Asker::Model);
                    let opened = permissions.open_request(session, call, &action, resources, preview, movable).await;
                    let approval = opened.map_err(|error| ToolsError::PermissionDenied(error.to_string()))?;
                    decision(permissions, approval, cancel).await?
                };
                settle(browser, domain, decision)?;
            }
        }
    }
    Ok(())
}

async fn decision(
    permissions: &PermissionManager,
    (id, answer, deadline): OpenApproval,
    cancel: &CancellationToken,
) -> std::result::Result<PermissionDecisionKind, ToolsError> {
    let decision = permissions.await_decision(&id, answer, deadline, cancel, None).await;
    decision.map_err(|_| ToolsError::Cancelled("browser permission cancelled".into()))
}

fn settle(
    browser: &BrowserSession,
    domain: String,
    decision: PermissionDecisionKind,
) -> std::result::Result<(), ToolsError> {
    if decision == PermissionDecisionKind::Reject {
        return Err(ToolsError::PermissionDenied(format!("Browser domain rejected: {domain}")));
    }
    browser.approve(&[domain]);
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
    let _hook = run_code_host::cancel_with(Some(&c), &ac);
    let policy = ApprovalPolicy::from(host.policy.lock().expect("policy").as_str());
    host.tokio_handle.block_on(approve(
        &host.browser,
        &host.permissions,
        &host.permission_session,
        &host.call_id,
        policy,
        &args,
        &ac,
        keeper.map_or(Asker::Script, |keeper| Asker::KeeperScript(keeper, &*host)),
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

async fn ask(call: &ToolCall, moved: Option<MovedApproval>) -> std::result::Result<(), ToolsError> {
    let (runner, cancel) = (&call.runner, &call.cancel);
    let (browser, permissions) = (&runner.browser, &*runner.permissions);
    if let Some((action, approval)) = moved {
        // The process before asked for this domain. The other ones have their turn after it.
        let domain = action.strip_prefix(DOMAIN_ACTION).unwrap_or(&action).to_owned();
        settle(browser, domain, decision(permissions, approval, cancel).await?)?;
    }
    let policy = ApprovalPolicy::from(call.policy.as_str());
    let session = runner.permission_session();
    approve(browser, permissions, session, call.id.as_str(), policy, &call.input, cancel, Asker::Model).await
}

/// The browser as a tool of the model itself, not of a script.
pub(super) async fn execute(call: &ToolCall, moved: Option<MovedApproval>) -> CallResult {
    let runner = &call.runner;
    ask(call, moved).await.map_err(|error| finish(call, failed(error.to_string())))?;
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
    use crate::runtime_bridge::test_support::{no_browser, Fixture};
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
                Asker::Model,
            )
            .await
        });
        f.until("the question", || !f.events(&sid, "permission.requested").is_empty()).await;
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
            Asker::Model,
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
            Asker::Model,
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
            &CancellationToken::new(),
            Asker::Model,
        )
        .await
        .is_err());
        assert_eq!(service.shutdown()["cleanup_complete"], true);
    }
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(clippy::await_holding_lock, reason = "the browser must work while the gateway is busy")]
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
            web: None,
            jobs: None,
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
            window_server: runner.window_server.clone(),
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
        // Longer than the browser of a test may take by itself: only a call that waits for the gateway takes this long.
        let result = tokio::time::timeout(Duration::from_secs(180), task).await.unwrap().unwrap().unwrap();
        drop(gateway_guard);
        if no_browser(&result.to_string()) {
            return;
        }
        assert_eq!(result["completed"].as_array().unwrap().len(), 2, "{result}");
        assert!(result["error"].as_str().unwrap().contains("timeout"));
        let (asked, status) = (std::time::Instant::now(), service.shutdown());
        assert_eq!(status["cleanup_complete"], true, "{status} after {:?}", asked.elapsed());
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
