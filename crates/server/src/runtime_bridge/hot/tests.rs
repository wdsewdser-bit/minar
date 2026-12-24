//! A hot switch adopts every turn it can, and one it cannot adopt ends by itself.

use super::*;
use crate::runtime_bridge::w11_review_tests::{command, Fixture};
use harness_providers::keeper_http::{KeeperHttpFrame, KeeperHttpOpen};
use harness_providers::BoxFuture;
use std::future::Future;

const DEPLOY: u64 = 71;

#[test]
fn batch_deadline_names_session_and_job() {
    let reason = rendezvous_error(&["park session_id=s1".into(), "session_id=s2 job_id=j2".into()]);
    assert!(
        reason.contains("batch rendezvous deadline")
            && reason.contains("session_id=s1")
            && reason.contains("job_id=j2")
    );
}

#[test]
fn lists_at_most_five_blockers_and_counts_the_rest() {
    let items: Vec<String> = (0..7).map(|i| format!("session_id=s{i} job_id=j{i} kind=run_code")).collect();
    let text = blocker_detail(&items);
    assert!(text.contains("job_id=j4") && !text.contains("job_id=j5") && text.ends_with("(+2 more)"), "{text}");
    assert_eq!(blocker_detail(&items[..1]), "session_id=s0 job_id=j0 kind=run_code");
}

/// A keeper that no longer has the response it was receiving.
struct LostStreams;
impl KeeperHttpClient for LostStreams {
    fn open(&self, _: KeeperHttpOpen) -> BoxFuture<std::result::Result<String, ProviderError>> {
        Box::pin(async { Err(gone()) })
    }
    fn reopen(&self, _: String) -> BoxFuture<std::result::Result<String, ProviderError>> {
        Box::pin(async { Err(gone()) })
    }
    fn attach(
        &self,
        _: String,
        _: u64,
    ) -> BoxFuture<std::result::Result<tokio::sync::mpsc::Receiver<KeeperHttpFrame>, ProviderError>> {
        Box::pin(async { Err(gone()) })
    }
    fn fence(&self, _: String, _: u64) -> BoxFuture<std::result::Result<bool, ProviderError>> {
        Box::pin(async { Ok(true) })
    }
    fn resume(&self, _: String, _: u64) -> BoxFuture<std::result::Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
    fn cancel(&self, _: String) -> BoxFuture<std::result::Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
}
fn gone() -> ProviderError {
    ProviderError::Transport { message: "synthetic: no such stream".into(), retryable: false }
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// An old brain whose `deploy_hot` tool parks the calling turn at its next step.
fn old_brain() -> Fixture {
    let f = Fixture::new();
    f.service.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let weak = Arc::downgrade(&f.service);
    f.service.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let weak = weak.clone();
        Box::pin(async move {
            weak.upgrade().unwrap().hot_arm_session(&sid, DEPLOY).await?;
            Ok(json!({"ok":true,"status":"queued","deploy_id":DEPLOY}))
        })
    });
    f
}

/// Fence an idle brain, and hold the gateway of its session during the polls that `busy` picks.
/// A tool holds the lock like this for a moment, whenever it looks something up.
async fn fence_while_busy(f: &Fixture, sid: &str, deploy: u64, busy: impl Fn(usize) -> bool) -> (Hot<Vec<u8>>, usize) {
    let gateway = Arc::clone(&f.service.sessions.lock().unwrap()[sid].session_tool_runner.gateway);
    let ingress = crate::HotWriteGate::default();
    let mut fence = std::pin::pin!(f.service.hot_fence_manifest(deploy, &ingress));
    let (mut polls, mut held) = (0, None);
    let ended = std::future::poll_fn(|cx| {
        polls += 1;
        held = if busy(polls) { held.take().or_else(|| Some(gateway.lock().unwrap())) } else { None };
        fence.as_mut().poll(cx)
    })
    .await;
    drop(held);
    f.service.hot_abort(deploy, None, "").await.unwrap();
    (ended, polls)
}

#[harness_fixture_test::test(start_paused = true)]
async fn a_switch_waits_for_a_gateway_that_is_busy_for_a_moment() {
    let f = old_brain();
    let sid = f.create();
    for moment in 1.. {
        let (ended, polls) = fence_while_busy(&f, &sid, moment as u64, |poll| poll == moment).await;
        assert!(ended.is_ok(), "busy at moment {moment} of {polls}: {}", ended.unwrap_err());
        if polls < moment {
            assert!(moment > 5, "the fence was watched at {moment} moments only");
            break;
        }
    }
}

#[harness_fixture_test::test(start_paused = true)]
async fn a_switch_given_up_for_a_busy_gateway_names_it() {
    let f = old_brain();
    let sid = f.create();
    let mut reasons = Vec::new();
    for from in 1.. {
        let (ended, _) = fence_while_busy(&f, &sid, from as u64, |poll| poll >= from).await;
        let Err(reason) = ended else { break };
        assert!(reason.contains(&format!("session_id={sid} gateway busy")), "busy from moment {from}: {reason}");
        reasons.push(reason);
    }
    assert!(reasons[0].starts_with("pre-drain deadline"), "{reasons:?}");
    assert!(reasons.last().unwrap().contains("batch rendezvous deadline"), "{reasons:?}");
}

/// Open a session, send it one message and wait until its turn is parked.
async fn parked(f: &Fixture, name: &str, script: Vec<ModelEvent>) -> String {
    let workspace = f._dir.path().join(name);
    std::fs::create_dir(&workspace).unwrap();
    let settings = json!({
        "workspace_path":workspace, "policy_id":"auto_approve", "baseline_tier":"low",
        "features_override":{"tool_surface_mode":"classic_tools","enable_rationale":false}
    });
    let created = f.service.session_create(&f.admin, command(&format!("create-{name}"), settings)).unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    f.model.scripts.lock().unwrap().push_back(script);
    send(f, &f.service, &sid, name).await;
    let handle = f.service.live_handle(&sid).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !handle.hot_native_parked(DEPLOY).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} did not park"));
    sid
}

async fn send(f: &Fixture, service: &Arc<RuntimeService>, sid: &str, id: &str) {
    let input = json!({"session_id":sid, "content":[{"type":"text","text":"go on"}], "skip_prefetch":true});
    service.turn_send(&f.admin, command(&format!("send-{id}"), input)).await.unwrap();
}

fn at_step_boundary(f: &Fixture) -> Vec<ModelEvent> {
    vec![ModelEvent::ToolCall {
        call_id: CallId::new("deploy-once"),
        name: "deploy_hot".into(),
        input: json!({"release_dir": f._dir.path()}),
    }]
}

fn inside_response() -> Vec<ModelEvent> {
    let native = json!({"stream_id":"gone","cut_offset":12,"head_received":true,"idle_timeout_ms":60_000,
        "decoder":{"kind":"anthropic","quota_bucket_id":"synthetic"}});
    vec![
        ModelEvent::TextDelta { text: "half an answer".into() },
        ModelEvent::NativeItemCaptured {
            item: harness_types::events::NativeItem {
                backend: "native-keeper".into(),
                kind: "keeper_fence".into(),
                payload: json!({"deploy_id":DEPLOY, "native":native}),
            },
        },
        ModelEvent::TextDelta { text: "never arrives".into() },
    ]
}

/// The next brain with every parked turn prepared, right before GO.
async fn bound(f: &Fixture) -> (Arc<RuntimeService>, Vec<u8>) {
    let old = &f.service;
    let manifest = old.hot_fence_manifest(DEPLOY, &crate::HotWriteGate::default()).await.unwrap();
    old.hot_commit_detach(DEPLOY, &manifest).await.unwrap();
    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(old.registry.get_provider("test").unwrap());
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    *registry.keeper_http.lock().unwrap() = Some(Arc::new(LostStreams));
    let bindings = old.default_bindings.lock().unwrap().clone();
    let new = Arc::new(RuntimeService::assemble_pre_resume(old.store.clone(), dispatcher, registry, bindings));
    f.restarts.lock().unwrap().push(new.clone());
    new.hot_bind_manifest(&manifest).await.unwrap();
    (new, manifest)
}

/// Send the verdict that lets the parked turns go on.
async fn resume(f: &Fixture, new: &RuntimeService) -> Hot<()> {
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "finished after the switch".into() }]);
    new.hot_resume_native(DEPLOY, None, Some("[部署 71] 已切换到 next。")).await
}

/// The other turn finishes in the new brain, and the lost one leaves a session that still works.
async fn assert_only_one_turn_ended(f: &Fixture, new: &Arc<RuntimeService>, kept: &str, lost: &str) {
    until("the adopted turn finishes", || !f.events(kept, "run.finished").is_empty()).await;
    assert_eq!(f.events(kept, "run.finished")[0]["status"], "succeeded");
    assert_eq!(f.events(kept, "run.started").len(), 1);

    until("the lost turn releases its claims", || {
        !new.pending_submissions.lock().unwrap().contains_key(lost)
            && !new.hot_user_turns.lock().unwrap().keys().any(|(sid, _)| sid == lost)
    })
    .await;
    assert_eq!(f.events(lost, "run.finished").len(), 1);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "answered again".into() }]);
    send(f, new, lost, "retry").await;
    until("the next turn of the lost session", || f.events(lost, "run.finished").len() == 2).await;
    assert_eq!(f.events(lost, "run.finished")[1]["status"], "succeeded");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_switch_ends_only_the_turn_whose_response_is_lost() {
    let f = old_brain();
    let lost = parked(&f, "lost", inside_response()).await;
    let run = f.events(&lost, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
    let stream = Arc::new(Mutex::new("gone".to_owned()));
    f.service.registry.native_stream_tracker.register(
        lost.clone(),
        run,
        stream,
        Default::default(),
        Arc::new(LostStreams),
    );
    let kept = parked(&f, "kept", at_step_boundary(&f)).await;
    let (new, manifest) = bound(&f).await;

    new.hot_attach_after_go(&manifest).await.unwrap();

    until("the lost turn ends", || !f.events(&lost, "run.finished").is_empty()).await;
    let end = &f.events(&lost, "run.finished")[0];
    assert_eq!(end["status"], "failed");
    assert!(end["reason"].as_str().unwrap().contains("热切换后没能接上这个回合"), "{end}");
    resume(&f, &new).await.unwrap();
    assert_only_one_turn_ended(&f, &new, &kept, &lost).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_switch_closes_the_run_that_its_session_refuses() {
    let f = old_brain();
    let refused = parked(&f, "refused", at_step_boundary(&f)).await;
    let kept = parked(&f, "kept", at_step_boundary(&f)).await;
    let (new, manifest) = bound(&f).await;
    new.live_handle(&refused).unwrap().shutdown().await.unwrap();

    new.hot_attach_after_go(&manifest).await.unwrap();

    let end = &f.events(&refused, "run.finished")[0];
    assert_eq!((&end["status"], &end["retryable"]), (&json!("cancelled"), &json!(true)));
    assert_eq!(end["reason"], "热切换后无法接管，可重试");
    let error = resume(&f, &new).await.unwrap_err();
    assert!(error.contains(&refused) && !error.contains(&kept), "only the broken session is named: {error}");
    assert_only_one_turn_ended(&f, &new, &kept, &refused).await;
}
