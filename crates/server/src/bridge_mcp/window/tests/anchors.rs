//! The excerpts of files that an entry of the ledger points to.

use super::*;
use crate::bridge_mcp::window::anchors::ANCHOR_BYTES;

fn anchor_entry(task: &str, path: &str, text: &str, rev: Option<&str>) -> Value {
    let mut anchor = json!({"path": path, "text": text});
    if let Some(rev) = rev {
        anchor["rev"] = json!(rev);
    }
    json!({
        "task_id": task, "title": "Check", "status":"in_progress", "text":"working",
        "next_step":"verify", "anchors": [anchor],
    })
}

fn wide_anchor_file(marker: &str) -> String {
    (0..9)
        .map(|i| if i == 3 { format!("{marker} {}", "字".repeat(145)) } else { "字".repeat(160) })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn anchor_byte_budget_keeps_other_small_ranges_and_reports_omissions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("large-a.txt"), wide_anchor_file("SHARED_TEXT")).unwrap();
    // Identical bodies in two different files are NOT equivalent sources.
    std::fs::write(root.join("large-b.txt"), wide_anchor_file("SHARED_TEXT")).unwrap();
    std::fs::write(root.join("small.txt"), "MATCH_SMALL\nFRESH_BODY").unwrap();
    let anchor = |task, path| anchor_entry(task, path, "SHARED_TEXT", None);
    let excerpt = snippets(
        root,
        &[
            anchor("first", "large-a.txt"),
            anchor("second", "large-a.txt"),
            anchor("other_file", "large-b.txt"),
            anchor_entry("unrelated", "small.txt", "MATCH_SMALL", None),
        ],
    );
    assert!(excerpt.len() <= ANCHOR_BYTES);
    assert_eq!(excerpt.matches("SHARED_TEXT").count(), 1, "{excerpt}");
    assert!(excerpt.contains(r#"tasks=["first","second"]"#));
    assert!(excerpt.contains("FRESH_BODY"));
    assert!(excerpt.contains("1 anchor record(s) omitted by the byte limit"));

    std::fs::write(root.join("large-a.txt"), "SAME_SMALL").unwrap();
    std::fs::write(root.join("large-b.txt"), "SAME_SMALL").unwrap();
    let separate = snippets(
        root,
        &[
            anchor_entry("first", "large-a.txt", "SAME_SMALL", None),
            anchor_entry("second", "large-b.txt", "SAME_SMALL", None),
        ],
    );
    assert_eq!(separate.matches("SAME_SMALL").count(), 2, "{separate}");
}

#[test]
fn anchor_revision_mismatch_does_not_pass_as_a_unique_fresh_match() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let old_rev = blake3::hash(b"ANCHOR\nOLD_NEIGHBOR").to_hex().to_string();
    let current = b"ANCHOR\nNEW_NEIGHBOR";
    let current_rev = blake3::hash(current).to_hex().to_string();
    std::fs::write(root.join("f.txt"), current).unwrap();
    let stale = anchor_entry("stale", "f.txt", "ANCHOR", Some(&old_rev));
    let stale_snippet = snippets(root, std::slice::from_ref(&stale));
    assert!(stale_snippet.contains(r#"task="stale" Anchor revision changed;"#));
    assert!(!stale_snippet.contains("NEW_NEIGHBOR"));
    let rev = current_rev[..8].to_ascii_uppercase();
    let fresh = anchor_entry("fresh", "f.txt", "ANCHOR", Some(&rev));
    let combined = snippets(root, &[stale, fresh, anchor_entry("legacy", "f.txt", "ANCHOR", None)]);
    assert_eq!(combined.matches("NEW_NEIGHBOR").count(), 1);
    assert!(combined.contains(r#"tasks=["fresh","legacy"]"#), "{combined}");

    std::fs::write(root.join("overlap.txt"), "aaaa").unwrap();
    assert!(snippets(root, &[anchor_entry("ambiguous", "overlap.txt", "aaa", None)]).contains("ambiguous"));
    let malformed = serde_json::from_value::<Entry>(anchor_entry("bad", "f.txt", "ANCHOR", Some("1234"))).unwrap();
    assert!(malformed.validate().unwrap_err().contains("anchors[0].rev"));
}

#[cfg(unix)]
#[test]
fn anchor_aliases_share_in_root_passages_without_exposing_link_targets() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("private.txt"), "MARKER\nDO_NOT_INCLUDE").unwrap();
    std::fs::write(dir.path().join("source.txt"), "MARKER\nSHARED_BODY").unwrap();
    symlink("source.txt", dir.path().join("alias.txt")).unwrap();
    symlink(outside.path().join("private.txt"), dir.path().join("external.txt")).unwrap();
    let excerpt = snippets(
        dir.path(),
        &[
            anchor_entry("first", "alias.txt", "MARKER", None),
            anchor_entry("second", "source.txt", "MARKER", None),
            anchor_entry("outside", "external.txt", "MARKER", None),
        ],
    );
    assert_eq!(excerpt.matches("SHARED_BODY").count(), 1);
    assert!(excerpt.contains(r#"tasks=["first","second"]"#), "{excerpt}");
    assert!(excerpt.contains(r#""external.txt" task="outside" Anchor moved"#));
    assert!(!excerpt.contains("DO_NOT_INCLUDE"));
    assert!(!excerpt.contains(outside.path().to_str().unwrap()));
}

#[tokio::test]
async fn handoff_packet_projects_shared_anchors_once_and_keeps_ledger_originals() {
    use harness_runtime::{
        FakeBackend, FakeStepScript, FakeToolRunner, SessionActorConfig, SessionActorHandle, TierRouterConfig,
        TurnRequest,
    };
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};
    use tokio::sync::Notify;

    let (dir, mut turn) = fixture();
    let shared = wide_anchor_file("MATCH_SHARED");
    std::fs::write(dir.path().join("shared.txt"), &shared).unwrap();
    std::fs::write(dir.path().join("small.txt"), "MATCH_TARGET\nUNRELATED_CURRENT_BODY").unwrap();
    std::fs::write(dir.path().join("stale.txt"), "MATCH_STALE\nDO_NOT_CARRY").unwrap();

    let sid = SessionId::new(&turn.session);
    let router = TierRouterConfig {
        session_id: sid.clone(),
        baseline_tier: Tier::Low,
        tier_bindings: vec![TierBindingInfo {
            tier: Tier::Low,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fixture"),
                model_id: "fixture".into(),
                default_thinking: ThinkingLevel::Off,
            },
            fallback: None,
        }],
        enabled_pool: vec![],
    };
    let config = SessionActorConfig::new(sid, HarnessFeatures::default(), router)
        .with_store(Arc::new(turn.store.clone()))
        .with_context_config(ContextAssemblyConfig::default());
    let backend = Arc::new(FakeBackend::default());
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let ready = started.notified();
    backend.push_script(FakeStepScript::text("done").with_barriers(started.clone(), release.clone()));
    let actor = SessionActorHandle::spawn(config, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let done = actor.submit_turn_channel(TurnRequest::new("Keep working")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), ready).await.expect("fake turn began");
    turn.run = backend.recorded_requests()[0].run_id.to_string();
    let mut reg = review_registration();
    reg.actor = Some(actor.downgrade());
    reg.workspace_root = dir.path().to_path_buf();

    turn.control(&reg, json!({"op":"observe","native":"old","request":"r","tokens":100})).await.unwrap();
    let hash = blake3::hash(shared.as_bytes()).to_hex().to_string();
    let expect = blake3::hash(b"MATCH_STALE\nOLD_NEIGHBOR").to_hex().to_string();
    let latest = anchor_entry("first", "shared.txt", "MATCH_SHARED", Some(&hash));
    for entry in [
        anchor_entry("stale", "stale.txt", "MATCH_STALE", Some(&expect)),
        anchor_entry("unrelated", "small.txt", "MATCH_TARGET", None),
        anchor_entry("second", "shared.txt", "MATCH_SHARED", None),
        latest.clone(),
    ] {
        assert_eq!(turn.execute_tool(&reg, "ledger_append", entry).await.unwrap()["recorded"], true);
    }
    let plan = turn.control(&reg, json!({"op":"prepare","native":"old"})).await.unwrap();
    assert_eq!(plan["switch"], true);
    let text = plan["prompt"].as_str().unwrap();
    let section = text
        .split_once("\n\nCurrent disk anchors:\n")
        .unwrap()
        .1
        .split_once("\n\nRecent completed actions:\n")
        .unwrap()
        .0;
    assert_eq!(section.matches("MATCH_SHARED").count(), 1);
    assert!(section.contains(r#"tasks=["first","second"]"#), "{section}");
    assert!(section.contains("UNRELATED_CURRENT_BODY"));
    assert!(section.contains("Anchor revision changed"));
    assert!(!section.contains("DO_NOT_CARRY"));
    let first_request = turn.state.lock().await.pending.as_ref().unwrap().first_sdk_request.clone().unwrap();
    assert_eq!(first_request.anchors_bytes as usize, section.len() + "\n\nCurrent disk anchors:\n".len());
    assert!(section.len() <= ANCHOR_BYTES);
    let ledger = turn.execute_tool(&reg, "ledger_read", json!({"task_id":"first"})).await.unwrap();
    assert_eq!(ledger["entries"][0]["anchors"], latest["anchors"]);

    release.notify_one();
    done.await.unwrap().unwrap();
    actor.shutdown().await.unwrap();
}
