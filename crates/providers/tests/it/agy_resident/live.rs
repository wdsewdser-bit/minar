//! The real `agy`, run by hand on Windows.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_providers::agy_bridge::{
    AgyBridge, AgyBridgeConfig, AgyCommandRunner, AgyTurnOptions, SpawnedAgyResident, SpawnedAgyTurn,
};
use harness_providers::BackendStream;
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::scripted_agy::transcript_steps;
use super::{CARBON, MODEL};
use crate::support::turn_events::{assert_finished, collect, text};

#[derive(Default)]
struct Live(Mutex<Vec<(u32, Vec<String>)>>);

impl AgyCommandRunner for Live {
    fn version(&self, bin: &Path) -> Result<String, ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.version(bin)
    }
    fn usage(&self, bin: &Path) -> Result<String, ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.usage(bin)
    }
    fn mcp_add(&self, bin: &Path, s: &str) -> Result<(), ProviderError> {
        harness_providers::agy_bridge::SystemAgyCommandRunner.mcp_add(bin, s)
    }
    fn spawn_turn(
        &self,
        _: &Path,
        _: &[String],
        _: &Path,
        _: &str,
        _: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        panic!("live resident must not fall back")
    }
    fn spawn_resident(
        &self,
        bin: &Path,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        let process = harness_providers::agy_bridge::SystemAgyCommandRunner.spawn_resident(bin, args, cwd, env)?;
        self.0.lock().unwrap().push((process.pid, args.to_vec()));
        Ok(process)
    }
}

async fn start_live(
    bridge: &AgyBridge,
    cwd: &Path,
    session: &str,
    run: &str,
    model: &str,
    prompt: &str,
) -> BackendStream {
    let options = AgyTurnOptions { resident: true, ..Default::default() };
    let cwd = cwd.to_string_lossy();
    bridge
        .run_turn_with_options(session, run, model, cwd, vec![], prompt, options, CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "paid AGY live acceptance"]
async fn live_resident_stream_acceptance() {
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let live = Arc::new(Live::default());
    let b = AgyBridge::with_runner(AgyBridgeConfig { auto_register_mcp: false, ..Default::default() }, live.clone());
    let sid = format!("live-json-{}", std::process::id());
    for (i, prompt) in [
        "只回复：一",
        "只回复：二",
        "只回复：三",
        "只回复：四",
        "只回复：五",
        "用约300个汉字介绍北斗七星，不调用工具",
        "从1数到2000，每个数字一行",
    ]
    .into_iter()
    .enumerate()
    {
        let start = std::time::Instant::now();
        let mut s = start_live(&b, &cwd, &sid, &i.to_string(), MODEL, prompt).await;
        let mut first = None;
        let mut counts = (0, 0);
        let mut body = String::new();
        let mut done = false;
        tokio::time::timeout(Duration::from_secs(210), async {
            while let Some(e) = std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await {
                match e.unwrap() {
                    BackendEvent::Model(ModelEvent::TextDelta { text }) => {
                        first.get_or_insert(start.elapsed());
                        counts.0 += 1;
                        body.push_str(&text);
                    }
                    BackendEvent::Model(ModelEvent::ReasoningDelta { .. }) => counts.1 += 1,
                    BackendEvent::Model(ModelEvent::Finished { .. }) => done = true,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        eprintln!(
            "round {} pid={} first={first:?} counts={counts:?} total={:?} last={:?}",
            i + 1,
            live.0.lock().unwrap()[0].0,
            start.elapsed(),
            body.lines().last().map(|x| x.chars().take(14).collect::<String>())
        );
        assert!(done && counts.0 > 0);
        if i == 5 {
            assert!(counts.0 > 1);
        }
        if i == 6 {
            assert!(body.trim_end().ends_with("2000"));
        }
    }
    assert_eq!(live.0.lock().unwrap().len(), 1);
    let cid = b.session_conversation_id(&sid).unwrap();
    let mut s = start_live(&b, &cwd, &sid, "cancel", MODEL, "输出1到500，一行一个").await;
    tokio::time::timeout(Duration::from_secs(45), async {
        while let Some(e) = std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await {
            if matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { .. }))) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let stop = std::time::Instant::now();
    assert!(b.cancel_resident_run_now(&sid, "cancel"));
    assert!(collect(s).await.iter().any(|x| matches!(x, Err(ProviderError::Cancelled))));
    eprintln!("cancel {:?}", stop.elapsed());
    let start = std::time::Instant::now();
    let mut next = start_live(&b, &cwd, &sid, "after", MODEL, "只回复 K7").await;
    let mut answer = String::new();
    let mut first = None;
    while let Some(e) = std::future::poll_fn(|cx| next.as_mut().poll_next(cx)).await {
        if let BackendEvent::Model(ModelEvent::TextDelta { text: t }) = e.unwrap() {
            first.get_or_insert(start.elapsed());
            answer.push_str(&t);
        }
    }
    assert_eq!(answer.trim(), "K7");
    assert_eq!(b.session_conversation_id(&sid).as_deref(), Some(cid.as_str()));
    assert_eq!(live.0.lock().unwrap().len(), 2);
    eprintln!("after cancel first={first:?} pid={}", live.0.lock().unwrap()[1].0);
    b.prewarm_resident_model(&sid, CARBON);
    while live.0.lock().unwrap().len() < 3 {
        sleep(Duration::from_millis(10)).await;
    }
    let e = collect(start_live(&b, &cwd, &sid, "carbon", CARBON, "只回复 C7").await).await;
    assert_finished(&e);
    assert_eq!(text(&e).trim(), "C7");
    assert_eq!(live.0.lock().unwrap().len(), 3);
    let brain = harness_providers::agy_bridge::default_brain_dir().unwrap();
    let steps = transcript_steps(&brain, &cid);
    assert_eq!(steps.iter().rev().find(|s| s["type"] == "PLANNER_RESPONSE").unwrap()["model"], CARBON);
    eprintln!("carbon PID={} conversation preserved", live.0.lock().unwrap()[2].0);
    b.close_session(&sid);
}
