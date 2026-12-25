//! The numbered notes of experience: what the model is offered, how they change, and how they reach the next window.

use super::super::experience::EVENT;
use super::*;

fn names(tools: &[Value]) -> Vec<&str> {
    tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect()
}

#[test]
fn numbered_notes_replace_work_style_only_when_enabled() {
    let (off, on) = (json!(definitions(false)).to_string(), json!(definitions(true)).to_string());
    assert!(off.contains("work_style") && !off.contains("experience.") && !off.contains("\"experience\""));
    assert!(on.contains("\"experience\"") && !on.contains("work_style"), "{on}");
    assert!(on.contains("add to experience what the next window"), "{on}");

    let base = vec![json!({"name":"run_code"})];
    let sdk = |tools: &[Value], mistakes, numbered| {
        let mut tools = tools.to_vec();
        extend(&mut tools, "inputSchema", WindowMode::ClaudeSdk, mistakes, numbered);
        tools
    };
    let plain = sdk(&base, false, false);
    assert_eq!(names(&plain), ["run_code", "context", "ledger_append", "ledger_read", "history"]);
    assert_eq!(sdk(&plain, false, false), plain, "a fork keeps the exact catalog");
    let numbered = sdk(&plain, false, true);
    assert_eq!(names(&numbered), names(&plain));
    assert_eq!(numbered, sdk(&base, false, true));
    assert_eq!(sdk(&numbered, false, true), numbered);
    assert_eq!(names(&sdk(&numbered, true, true)).last(), Some(&MISTAKE_TOOL));
}

#[tokio::test]
async fn numbered_notes_keep_their_words_and_change_only_by_number() {
    let (_dir, mut turn, reg, finish) = active_window_fixture().await;
    let entry = |experience: Value| json!({"task_id":"task","title":"Work","status":"in_progress","text":"Ready","next_step":"Verify","experience":experience});
    let count = |turn: &WindowTurn, kind: &str| {
        let sql = "SELECT COUNT(*) FROM event WHERE type=?1";
        turn.store.read_with(|db| Ok(db.query_row(sql, [kind], |row| row.get::<_, i64>(0))?)).unwrap()
    };
    // Off: not a field of ledger_append, and nothing is stored.
    let off = turn.execute_tool(&reg, "ledger_append", entry(json!({"add":["x"]}))).await.unwrap_err();
    assert!(off.contains("experience"), "{off}");
    turn.numbered_experience = true;
    let target = "cargo test 要先设 CARGO_TARGET_DIR；否则会全部重编。\n改完再跑。";
    let first =
        turn.execute_tool(&reg, "ledger_append", entry(json!({"add":["读 20 个文件约 30KB", target]}))).await.unwrap();
    assert_eq!(first["experience"], json!({"kept":2,"numbers":[1,2]}));
    // Correct E1, confirm E2 by the name it is shown under, repeat its words, and name one that does not exist.
    let change = json!({"add":["读 20 个文件约 60KB", target],"drop":[1],"used":["E2",9]});
    let second = turn.execute_tool(&reg, "ledger_append", entry(change)).await.unwrap();
    assert_eq!(second["experience"], json!({"kept":2,"numbers":[3,2],"unknown":[9]}));
    let section = turn.experience().unwrap().section();
    let shown = format!("\nE3 读 20 个文件约 60KB\nE2 {}", target.replace('\n', "\n  "));
    assert!(section.ends_with(&shown), "{section}");
    // Nothing to change, nothing written.
    let events = count(&turn, EVENT);
    let idle = json!({"add":[" "],"drop":[],"used":[]});
    let idle = turn.execute_tool(&reg, "ledger_append", entry(idle)).await.unwrap();
    assert!(idle.get("experience").is_none());
    turn.execute_tool(&reg, "ledger_append", entry(Value::Null)).await.unwrap();
    // A note that is too long refuses the whole call.
    let ledgers = count(&turn, "context.bridge_ledger");
    for (experience, reason) in [
        (json!({"add":["ok", "长".repeat(201)]}), "experience.add[1] is 603 UTF-8 bytes; maximum is 600"),
        (json!({"add":vec!["y".repeat(600); 11]}), "maximum is 6000 bytes per call"),
        (json!({"keep":[1]}), "unknown field"),
    ] {
        let refused = turn.execute_tool(&reg, "ledger_append", entry(experience)).await.unwrap_err();
        assert!(refused.contains(reason), "{refused}");
    }
    assert_eq!((count(&turn, EVENT), count(&turn, "context.bridge_ledger")), (events, ledgers));
    // Notes pushed out of view stay searchable, and using one brings it back.
    for part in 0..2 {
        let add: Vec<String> = (0..9).map(|i| format!("filler {part}{i} {}", "z".repeat(580))).collect();
        turn.execute_tool(&reg, "ledger_append", entry(json!({"add":add}))).await.unwrap();
    }
    let section = turn.experience().unwrap().section();
    // Room left by the long ones goes to a shorter, older note.
    assert!(
        section.contains("\nE21 filler 18") && section.contains("\nE3 ") && !section.contains("\nE2 "),
        "{section}"
    );
    assert!(section.contains("(9 more not shown."), "{section}");
    let search = |words: &str| json!({"experience":words});
    let found = turn.execute_tool(&reg, "ledger_read", search("重编 cargo_target_dir")).await.unwrap();
    assert_eq!(found, json!({"experience":[{"n":2,"text":target}],"matches":1,"kept":20}));
    assert_eq!(turn.execute_tool(&reg, "ledger_read", search("E3")).await.unwrap()["experience"][0]["n"], 3);
    assert_eq!(turn.execute_tool(&reg, "ledger_read", search("nowhere")).await.unwrap()["matches"], 0);
    // A dropped number is never given out again.
    let change = json!({"add":["新的一条"],"drop":[21],"used":[2]});
    let back = turn.execute_tool(&reg, "ledger_append", entry(change)).await.unwrap();
    assert_eq!(back["experience"]["numbers"], json!([22]));
    let read = turn.execute_tool(&reg, "ledger_read", json!({"task_id":"","experience":""})).await.unwrap();
    assert_eq!(read["entries"].as_array().unwrap().len(), 1);
    assert!(read["experience"].as_str().unwrap().contains("\nE22 新的一条\nE2 cargo test"), "{read}");
    finish.await;
}

#[tokio::test]
async fn numbered_notes_take_over_a_stored_paragraph_once_and_travel_in_both_handoffs() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, mut turn, reg, finish) = active_window_fixture().await;
    turn.limit = 256_000;
    turn.observe(&json!({"native":"old","request":"m","tokens":100_000})).await.unwrap();
    let mut entry = json!({"task_id":"task","title":"Work","status":"in_progress","text":"Ready","next_step":"Verify",
        "standing":"RULES","work_style":"Batch reads; run tests last."});
    turn.execute_tool(&reg, "ledger_append", entry.clone()).await.unwrap();
    turn.numbered_experience = true;
    entry.as_object_mut().unwrap().remove("work_style");
    let taken = turn.execute_tool(&reg, "ledger_append", entry.clone()).await.unwrap();
    assert_eq!(taken["experience"], json!({"kept":1,"numbers":[1]}));
    assert!(turn.entries(Some("task")).unwrap()[0].get("work_style").is_none());
    entry["experience"] = json!({"add":["Tests take 160 s."]});
    turn.execute_tool(&reg, "ledger_append", entry.clone()).await.unwrap();
    let native = turn.handoff_prompt(&reg, &[]).await.unwrap();
    let bridge = turn.prepare(&reg, &json!({"native":"old"})).await.unwrap()["prompt"].as_str().unwrap().to_owned();
    for prompt in [native, bridge] {
        let at = prompt.find("\nE2 Tests take 160 s.\nE1 Batch reads; run tests last.").expect(&prompt);
        assert!(prompt.find("RULES").unwrap() < at && at < prompt.find("Task ledger (latest per task)").unwrap());
        assert_eq!(prompt.matches("Batch reads").count(), 1, "{prompt}");
    }
    // Dropped for good, although older entries still hold the paragraph.
    entry["experience"] = json!({"drop":[1]});
    turn.execute_tool(&reg, "ledger_append", entry.clone()).await.unwrap();
    entry.as_object_mut().unwrap().remove("experience");
    assert!(turn.execute_tool(&reg, "ledger_append", entry).await.unwrap().get("experience").is_none());
    assert!(!turn.experience().unwrap().section().contains("Batch reads"));
    finish.await;
}
