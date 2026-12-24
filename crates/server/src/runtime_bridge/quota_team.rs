//! Team quota uses the existing wait rows and the directed team inbox.
//! Only the five-hour notice of a running member goes to the member itself, like for every other child.
use super::*;

const ACTIVE_RUN: &str = "r.state IN ('starting','running','gated','stopping')";

pub(super) fn root_is_ultra(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|db| {
        Ok(db.query_row(
            "SELECT COALESCE((SELECT json_extract(settings_json,'$.ultra') FROM session
         WHERE id=?1 AND parent_session_id IS NULL),0)",
            [sid],
            |r| r.get(0),
        )?)
    })?)
}

pub(in crate::runtime_bridge) fn is_member(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|db| {
        Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM team_card WHERE child=?1)", [sid], |r| r.get(0))?)
    })?)
}

pub(super) fn tick(runtime: &RuntimeService, cache: &HashMap<String, Vec<Window>>, now: i64) -> Result<()> {
    let sql = format!(
        "SELECT c.child,c.owner,lead.owner,COALESCE(r.backend_id,s.backend_id),
        COALESCE(r.model_id,s.model_id),r.id IS NOT NULL
        FROM team_cards c JOIN session s ON s.id=c.child LEFT JOIN team_cards lead ON lead.child=c.owner
        LEFT JOIN team_residents resident ON resident.child=c.child
        LEFT JOIN run r ON r.session_id=s.id AND {ACTIVE_RUN}
        WHERE s.state IN ('idle','running') AND
            (c.state='running' OR resident.phase IN ('standby','quota_paused'))
        ORDER BY (lead.child IS NOT NULL),c.admitted"
    );
    let branches = runtime.store.read_with(|db| {
        let mut q = db.prepare(&sql)?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })?;
    let routes: Vec<_> = branches
        .into_iter()
        .filter_map(|(sid, owner, root, provider, model, running)| {
            let account = current_account(&runtime.registry, &provider, &model)?;
            let windows = cache.get(&account)?;
            let warn_only = has_quota_alternate(&runtime.registry, &provider, &account);
            Some((Target { sid, account, provider, model }, owner, root, running, warn_only, windows))
        })
        .collect();
    // `wrap_child` asks these to stop. News about a member on the same account adds nothing to that.
    let asked: BTreeSet<(&str, &str)> = routes
        .iter()
        .filter(|(.., running, warn_only, _)| *running && !warn_only)
        .map(|(target, ..)| (target.sid.as_str(), target.account.as_str()))
        .collect();
    for (target, owner, root, running, warn_only, windows) in &routes {
        for &window in *windows {
            if *warn_only {
                record_notice(&runtime.dispatcher, target, window, now, true)?;
                continue;
            }
            let recipients = [Some(owner.as_str()), root.as_deref()].map(|recipient| {
                recipient.filter(|sid| {
                    window.period != Period::FiveHour || !asked.contains(&(*sid, target.account.as_str()))
                })
            });
            notice(&runtime.dispatcher, target, Some(&target.sid), &recipients, window, now, *running, false)?;
        }
    }
    Ok(())
}

pub(super) fn root_notice(
    runtime: &RuntimeService,
    target: &Target,
    window: Window,
    now: i64,
    switch: bool,
) -> Result<()> {
    let running = runtime.store.read_with(|db| {
        Ok(db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM run r WHERE r.session_id=?1 AND {ACTIVE_RUN})"),
            [&target.sid],
            |r| r.get::<_, bool>(0),
        )?)
    })?;
    notice(&runtime.dispatcher, target, None, &[], window, now, running, switch)
}

fn notice(
    dispatcher: &Dispatcher,
    target: &Target,
    source: Option<&str>,
    ancestors: &[Option<&str>],
    window: Window,
    now: i64,
    running: bool,
    switch: bool,
) -> Result<()> {
    let target = target.clone();
    let source = source.map(str::to_owned);
    let ancestors: Vec<_> = ancestors.iter().flatten().map(|s| s.to_string()).collect();
    let Window { period, used, reset } = window;
    let reset_at = harness_types::clock::utc_iso(reset);
    let own_reading = format!("{}已用 {used:.1}%", period.label());
    let branch_reading = format!("一个直属分支的{own_reading}");
    let own_text = if switch && running {
        persistent::SWITCH_NOTICE.to_owned()
    } else {
        format!(
            "{own_reading}（提醒生成时的读数）；当时预计于 {reset_at}（UTC）重置。{}",
            match period {
                Period::Week => "请更新台账后继续；不安排暂停或保活。",
                Period::FiveHour if running => CHILD_WRAP,
                Period::FiveHour => "当前没有运行中的回合；不会为了此提醒新开一轮。",
            }
        )
    };
    let branch_text =
        format!("{branch_reading}（提醒生成时的读数）；当时预计于 {reset_at}（UTC）重置。只有受影响的路由需要收尾。");
    dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? {
                return Ok(());
            }
            for (sid, message, reading) in std::iter::once((&target.sid, &own_text, &own_reading))
                .chain(ancestors.iter().map(|s| (s, &branch_text, &branch_reading)))
            {
                // Even when a descendant already warned the lead/root about this account,
                // its own running route still needs an independent wait.
                if sid == &target.sid && running && period == Period::FiveHour {
                    tx.execute(
                        "INSERT OR IGNORE INTO quota_wait(session_id,account,provider_id,model_id,reset_at_ms,rejected)
                    VALUES (?1,?2,?3,?4,?5,0)",
                        (sid, &target.account, &target.provider, &target.model, reset),
                    )?;
                    // A running member reads the notice as an input of its own; `wrap_child` records it.
                    if source.is_some() {
                        continue;
                    }
                }
                let fresh = tx.execute(
                    "INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
                SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
                ON CONFLICT(session_id,account,window) DO UPDATE SET reset_at_ms=excluded.reset_at_ms
                WHERE quota_notice.reset_at_ms<=?5",
                    (sid, &target.account, period.id(), reset, now),
                )?;
                if fresh == 0 {
                    continue;
                }
                // A root has no producer card. It can still receive this system
                // fact via the same next-request/SDK tool-batch inbox.
                tx.execute(
                    "INSERT INTO team_fact(producer,body,owner_fallback,kind,actor,recipient)
                VALUES (?1,?2,0,'quota_notice','harness',?3)",
                    (source.as_deref(), message, sid),
                )?;
                let mut warning = json!({"code":"QUOTA_HIGH","provider_id":target.provider,
                "message":format!("订阅额度提醒：{reading}。"),"window":period.id(),
                "used_percent":used,"reset_at_ms":reset});
                if source.is_none() && sid == &target.sid && period == Period::FiveHour && running {
                    // Capture the actual recipient and cursor; a pending (unread)
                    // notice must not mark a completed task as quota-paused.
                    warning["wrap_fact"] = json!(tx.last_insert_rowid());
                    let run: Option<String> = tx.query_row(
                        &format!("SELECT (SELECT r.id FROM run r WHERE r.session_id=?1 AND {ACTIVE_RUN} LIMIT 1)"),
                        [sid],
                        |r| r.get(0),
                    )?;
                    warning["wrap_run"] = json!(run);
                }
                let mut target = target.clone();
                target.sid = sid.clone();
                let (id, _) = notification(&target, period.notice(), reset, message);
                let seq: i64 =
                    tx.query_row("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq", [sid], |r| {
                        r.get(0)
                    })?;
                tx.execute(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                VALUES (?1,?2,?3,'provider.warning',1,?4,?5)",
                    (format!("evt_{id}"), sid, seq, now, warning.to_string()),
                )?;
            }
            Ok(())
        })?)
    })
}

pub(super) fn release(store: &Store, due: Vec<(Target, i64)>, now: i64) -> Result<()> {
    // Exact recorded waits, not notices or a timestamp heuristic. Includes a
    // grandchild's direct rejection even if its lead uses a different account.
    let mut groups = BTreeMap::<(String, String), Vec<(Target, i64)>>::new();
    for (target, reset) in due {
        let (root, owns_team_recovery) = store.read_with(|db| {
            Ok(db.query_row(
                "SELECT COALESCE(lead.owner,c.owner,?1),
                EXISTS(SELECT 1 FROM job j JOIN team_card card ON card.job_id=j.id WHERE j.session_id=?1)
                OR EXISTS(SELECT 1 FROM job_notification n WHERE n.session_id=?1 AND n.kind='quota.resume'
                          AND json_extract(n.payload,'$.team_retry_account')=?2)
             FROM (SELECT ?1 AS sid)
             LEFT JOIN team_cards c ON c.child=sid LEFT JOIN team_cards lead ON lead.child=c.owner",
                (&target.sid, &target.account),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
            )?)
        })?;
        // Expiration gates new team work, not recovery of its existing branches.
        if root == target.sid && !owns_team_recovery {
            release_due(store, &target, reset, now)?;
        } else {
            groups.entry((root, target.account.clone())).or_default().push((target, reset));
        }
    }
    for ((root, _), waits) in groups {
        store.write_with(move |tx, _| {
            if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))?
                || harness_store::job_notifications::job_wakes_paused_for_quota(tx, &root)? { return Ok(()); }
            let own = waits.iter().any(|(target, _)| target.sid == root);
            let mut branches = BTreeMap::<String, String>::new();
            let mut paused = Vec::new();
            let mut trigger = None;
            for (target, reset) in &waits {
                let taken = tx.execute("DELETE FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms=?3",
                    (&target.sid,&target.account,reset))?;
                if taken == 0 { continue; }
                if target.sid == root {
                    trigger = Some((target, *reset));
                    // Ordinary children have a wrap-up notice but no individual wait.
                    let mut q = tx.prepare(PAUSED_SUBAGENTS)?;
                    paused = q.query_map(paused_subagent_params(target, *reset, true), |r| r.get(0))?
                        .collect::<std::result::Result<Vec<String>, _>>()?;
                    let mut retry = tx.prepare("SELECT DISTINCT c.child,COALESCE(c.label,c.child)
                        FROM job_notification n JOIN json_each(n.payload,'$.team_branches') b
                        JOIN team_cards c ON c.child=b.key AND c.owner=?1
                        WHERE n.session_id=?1 AND n.kind='quota.resume'
                        AND json_extract(n.payload,'$.team_retry_account')=?2
                        AND c.state<>'cancelled' AND c.card_state<>'accepted'
                        AND (c.kind NOT IN ('one_shot','review') OR c.state<>'succeeded')")?;
                    let rows = retry.query_map((&root,&target.account), |r| Ok((r.get(0)?,r.get(1)?)))?;
                    for row in rows {
                        let (id,label) = row?;
                        branches.insert(id,label);
                    }
                    // Atomically consume the carried branches with the wait.
                    tx.execute("UPDATE job_notification SET payload=json_remove(payload,'$.team_retry_account')
                        WHERE session_id=?1 AND kind='quota.resume' AND json_extract(payload,'$.team_retry_account')=?2",
                        (&root,&target.account))?;
                    continue;
                }
                // A completed one-shot/review has no work to restart. A lead
                // awaiting verification can be resumed to recover a member.
                let mut stmt = tx.prepare("SELECT c.owner,lead.child,COALESCE(lead.label,lead.child),
                    COALESCE(c.label,c.child) FROM team_cards c LEFT JOIN team_cards lead ON lead.child=c.owner
                    LEFT JOIN team_residents resident ON resident.child=c.child
                    WHERE c.child=?1 AND c.state<>'cancelled' AND c.card_state<>'accepted'
                    AND (c.kind='lead' OR (c.kind='resident' AND resident.phase<>'released')
                        OR (c.kind IN ('one_shot','review') AND c.state<>'succeeded'))
                    AND (lead.child IS NULL OR (lead.state<>'cancelled' AND lead.card_state<>'accepted'))")?;
                let mut rows = stmt.query([&target.sid])?;
                let Some(row) = rows.next()? else { continue };
                let owner: String = row.get(0)?;
                let lead: Option<String> = row.get(1)?;
                let lead_label: Option<String> = row.get(2)?;
                let label: String = row.get(3)?;
                if let (Some(lead), Some(lead_label)) = (lead,lead_label) {
                    branches.insert(lead, lead_label);
                    let detail = format!("额度已恢复。检查成员 {label} ({}) 的报告，只在还有任务时用 subagent resume；不要换路由。",target.sid);
                    tx.execute("INSERT INTO team_fact(producer,body,owner_fallback,kind,actor,recipient)
                        VALUES (?1,?2,0,'quota_resume','harness',?3)", (&target.sid, detail, &owner))?;
                } else {
                    branches.insert(target.sid.clone(), label);
                }
                if trigger.is_none_or(|(_, old)| *reset > old) { trigger = Some((target, *reset)); }
            }
            if branches.is_empty() && !own { return Ok(()); }
            let Some((trigger, reset)) = trigger else { return Ok(()); };
            let target = Target { sid: root.clone(), ..trigger.clone() };
            let mut summary = RESUME.to_owned();
            if !branches.is_empty() {
                let labels = branches.iter().map(|(id,label)|format!("{label} ({id})")).collect::<Vec<_>>().join("、");
                summary.push_str(&format!("\n受影响的直属分支：{labels}。只用 subagent resume 恢复仍有工作的直属卡，组长再处理它的成员；不要换路由。"));
            }
            append_paused_subagents(&mut summary, &paused);
            let (id,payload) = notification(&target,"quota.resume",reset,&summary);
            let mut payload: Value = serde_json::from_str(&payload)?;
            if !branches.is_empty() { payload["team_branches"] = json!(branches); }
            harness_store::enqueue_job_notification_in_tx(tx,&id,&root,"quota.resume",&payload.to_string(),now)?;
            Ok(())
        })?;
    }
    Ok(())
}

pub(in crate::runtime_bridge) fn wait_at(store: &Store, sid: &str, account: &str) -> Result<Option<i64>> {
    Ok(store.read_with(|db| {
        Ok(db.query_row(
            &format!(
                "SELECT MAX(reset_at_ms) FROM quota_wait WHERE session_id=?1 AND account=?2
            AND NOT EXISTS(SELECT 1 FROM team_residents WHERE child=?1 AND phase='released') AND ({ENABLED})"
            ),
            (sid, account),
            |r| r.get(0),
        )?)
    })?)
}

pub(in crate::runtime_bridge) fn checkpointed(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM team_card c JOIN quota_wait w ON w.session_id=c.child
          WHERE c.child=?1 AND EXISTS (SELECT 1 FROM ledger_note n WHERE n.session_id=?1 AND n.task_key IS NOT NULL
            AND n.status IN ('todo','active','blocked','unverified_evidence')
            AND n.rowid=(SELECT latest.rowid FROM ledger_note latest
                WHERE latest.session_id=?1 AND latest.task_key=n.task_key
                ORDER BY latest.created_at_ms DESC, latest.rowid DESC LIMIT 1)))",
            [sid],
            |r| r.get(0),
        )?)
    })?)
}

pub(in crate::runtime_bridge) fn settle(store: &Store, sid: &str, status: &str) -> Result<()> {
    if !matches!(status, "interrupted" | "succeeded") || !is_member(store, sid)? {
        return Ok(());
    }
    let sid = sid.to_owned();
    Ok(store.write_with(move |tx, _| {
        tx.execute("DELETE FROM quota_wait WHERE session_id=?1", [&sid])?;
        Ok(())
    })?)
}
