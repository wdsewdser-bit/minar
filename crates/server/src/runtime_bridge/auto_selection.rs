use super::*;
use harness_types::auto_tier::AutoSelection;
/// Last complete assistant response in the active actor window.
pub(super) fn assistant_tail(window: &[Message]) -> String {
    let text =
        window.iter().rev().find(|m| m.role == Role::Assistant && m.complete).map(message_text).unwrap_or_default();
    text.chars().rev().take(1500).collect::<String>().chars().rev().collect()
}
pub(super) fn last(store: &Store) -> Option<AutoSelection> {
    store
        .read_with(|c| {
            let raw: Option<String> =
                c.query_row("SELECT value_json FROM meta WHERE key='auto_selection:last'", [], |r| r.get(0)).ok();
            Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
        })
        .ok()
        .flatten()
}
pub(super) fn load(store: &Store, sid: &str) -> Option<AutoSelection> {
    store
        .read_with(|c| {
            let raw: Option<String> = c
                .query_row("SELECT value_json FROM meta WHERE key=?1", [format!("auto_selection:{sid}")], |r| r.get(0))
                .ok();
            if let Some(raw) = raw {
                return Ok(serde_json::from_str(&raw).ok());
            }
            let row: Option<(String, String)> = c
                .query_row("SELECT baseline_tier,current_thinking FROM session WHERE id=?1", [sid], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .ok();
            Ok(row.and_then(|(t, e)| Some(AutoSelection::manual(parse_tier(&t).ok()?, parse_thinking(&e).ok()?))))
        })
        .ok()
        .flatten()
}
#[cfg(test)]
mod tests {
    use super::super::test_support::{command, Fixture};
    use super::*;
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn metadata_and_repeated_selection_do_not_change_new_session_defaults() {
        let f = Fixture::new();
        let create = |id, tier, effort| {
            f.service
                .session_create(
                    &f.admin,
                    command(
                        id,
                        json!({
                            "workspace_id":"isolated", "baseline_tier":tier, "thinking":effort,
                        }),
                    ),
                )
                .unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let old = create("old", "xhigh", "high");
        let latest = create("latest", "low", "low");
        for (id, patch) in [
            ("rename-old", json!({"title":"整理旧会话"})),
            ("same-selector", json!({"baseline_tier":"xhigh","thinking":"high"})),
        ] {
            f.service
                .session_update(
                    &f.admin,
                    command(
                        id,
                        json!({
                            "session_id":old, "expected_seq":f.seq(&old), "patch":patch,
                        }),
                    ),
                )
                .await
                .unwrap();
            assert_eq!(last(&f.service.store), load(&f.service.store, &latest));
        }
        let created = f
            .service
            .session_create(
                &f.admin,
                command(
                    "new",
                    json!({
                        "workspace_id":"isolated", "baseline_tier":"med", "inherit_auto_selection":true,
                    }),
                ),
            )
            .unwrap();
        let inherited = load(&f.service.store, created["session_id"].as_str().unwrap()).unwrap();
        assert_eq!(inherited.baseline_tier, Tier::Low);
        assert_eq!(inherited.baseline_thinking, ThinkingLevel::Low);
        f.shutdown().await;
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tier_switch_with_null_thinking_uses_new_tier_default() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.session_update(&f.admin,command("pin-max",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"baseline_tier":"high","thinking":"max"}}))).await.unwrap();
        f.service.session_update(&f.admin,command("switch",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"baseline_tier":"low","explicit_model":null,"thinking":null}}))).await.unwrap();
        let (thinking,setting,default):(String,Option<String>,String)=f.service.store.read_with(|c|Ok(c.query_row(
   "SELECT s.current_thinking,json_extract(s.settings_json,'$.thinking'),(SELECT default_thinking FROM tier_binding WHERE tier='low' AND scope='machine' LIMIT 1) FROM session s WHERE s.id=?1",[&sid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)).unwrap();
        assert_eq!(setting, None);
        assert_eq!(thinking, default);
        assert_ne!(thinking, "max");
        f.shutdown().await;
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manual_auto_lock_and_new_session_inheritance_are_explicit_and_durable() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.session_update(&f.admin,command("manual-high",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"baseline_tier":"high","thinking":"high"}}))).await.unwrap();
        let s = load(&f.service.store, &sid).unwrap();
        assert!(!s.tier_auto && !s.effort_auto);
        assert_eq!(s.baseline_thinking, ThinkingLevel::High);
        let mut automatic = s.clone();
        automatic.effort_auto = true;
        f.service
            .session_update(
                &f.admin,
                command(
                    "automatic",
                    json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"auto_tier_selection":automatic}}),
                ),
            )
            .await
            .unwrap();
        assert!(load(&f.service.store, &sid).unwrap().effort_auto);
        let created = f
            .service
            .session_create(
                &f.admin,
                command("inherit-auto", json!({"workspace_id":"isolated","inherit_auto_selection":true})),
            )
            .unwrap();
        let sid2 = created["session_id"].as_str().unwrap();
        assert_eq!(load(&f.service.store, sid2).unwrap(), automatic);
        f.service
            .session_update(
                &f.admin,
                command("lock", json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"thinking":"high"}})),
            )
            .await
            .unwrap();
        let locked = load(&f.service.store, &sid).unwrap();
        assert!(!locked.effort_auto);
        assert_eq!(locked.baseline_thinking, ThinkingLevel::High);
        let created = f
            .service
            .session_create(
                &f.admin,
                command("inherit-manual", json!({"workspace_id":"isolated","inherit_auto_selection":true})),
            )
            .unwrap();
        assert_eq!(load(&f.service.store, created["session_id"].as_str().unwrap()).unwrap(), locked);
        assert!(!load(&f.restart().store, &sid).unwrap().effort_auto);
    }
}
