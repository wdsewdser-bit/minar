//! Team quota uses the existing wait rows and the directed team inbox.
//! Only the five-hour notice of a running member goes to the member itself, like for every other child.
use super::*;
use rusqlite::{Connection, OptionalExtension, Transaction};

type StoreResult<T> = std::result::Result<T, harness_store::StoreError>;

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

/// One session whose account runs low, as its team sees it.
struct Branch<'a> {
    target: &'a Target,
    /// The card of a member. A root has none.
    producer: Option<&'a str>,
    running: bool,
    /// The session goes on with another account right after its current step.
    switch: bool,
}

pub(super) fn tick(runtime: &RuntimeService, nearly_used: &NearlyUsed, now: i64) -> Result<()> {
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
    let members: Vec<(String, String, Option<String>, String, String, bool)> = runtime.store.read_with(|db| {
        let mut q = db.prepare(&sql)?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    let routes: Vec<_> = members
        .into_iter()
        .filter_map(|(sid, owner, root, provider, model, running)| {
            let account = current_account(&runtime.registry, &provider, &model)?;
            let windows = nearly_used.get(&account)?;
            let has_alternate = has_quota_alternate(&runtime.registry, &provider, &account);
            Some((Target { sid, account, provider, model }, owner, root, running, has_alternate, windows))
        })
        .collect();
    // `wrap_child` asks these to stop. News about a member on the same account adds nothing to that.
    let asked: BTreeSet<(&str, &QuotaAccount)> = routes
        .iter()
        .filter(|(.., running, has_alternate, _)| *running && !has_alternate)
        .map(|(target, ..)| (target.sid.as_str(), &target.account))
        .collect();
    for (target, owner, root, running, has_alternate, windows) in &routes {
        for &window in *windows {
            if *has_alternate {
                warn_about_pool(runtime, target, window, now)?;
                continue;
            }
            let ancestors: Vec<&str> = std::iter::once(owner)
                .chain(root)
                .map(String::as_str)
                .filter(|sid| window.period != Period::FiveHour || !asked.contains(&(*sid, &target.account)))
                .collect();
            let branch = Branch { target, producer: Some(&target.sid), running: *running, switch: false };
            notice(runtime, &branch, &ancestors, window, now)?;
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
    let running = runtime.store.read_with(|db| Ok(active_run(db, &target.sid)?.is_some()))?;
    notice(runtime, &Branch { target, producer: None, running, switch }, &[], window, now)
}

fn active_run(db: &Connection, sid: &str) -> rusqlite::Result<Option<String>> {
    db.query_row(
        &format!("SELECT (SELECT r.id FROM run r WHERE r.session_id=?1 AND {ACTIVE_RUN} LIMIT 1)"),
        [sid],
        |r| r.get(0),
    )
}

/// Tells a session and those above it in the team that a window is nearly used up: a fact in the inbox of each.
fn notice(runtime: &RuntimeService, branch: &Branch<'_>, ancestors: &[&str], window: Window, now: i64) -> Result<()> {
    let Branch { target, running, .. } = *branch;
    let Window { period, reset, .. } = window;
    let waits = running && period == Period::FiveHour;
    // A running member reads this notice as an input of its own, which `wrap_child` records.
    let own = (!waits || branch.producer.is_none()).then_some(target.sid.as_str());
    let recipients: Vec<String> = own.into_iter().chain(ancestors.iter().copied()).map(str::to_owned).collect();
    let news = runtime.store.read_with(|c| {
        if waits && !has_wait(c, target)? {
            return Ok(true);
        }
        for sid in &recipients {
            if !announced(c, sid, &target.account, period, now)? {
                return Ok(true);
            }
        }
        Ok(false)
    })?;
    if !news {
        return Ok(());
    }
    let own_text = own_text(branch, window);
    let branch_text =
        format!("{} Only the work on that account has to wrap up.", at_that_time("one of your branches", window));
    let (target, producer) = (target.clone(), branch.producer.map(str::to_owned));
    runtime.dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            if !enabled(tx)? {
                return Ok(());
            }
            if waits {
                // Its route needs a wait of its own, even when another member already told everyone about this account.
                tx.execute(
                    "INSERT OR IGNORE INTO quota_wait(session_id,account,provider_id,model_id,reset_at_ms,rejected)
                    VALUES (?1,?2,?3,?4,?5,0)",
                    (&target.sid, &target.account, &target.provider, &target.model, reset),
                )?;
            }
            for sid in &recipients {
                if !claim_notice(tx, sid, &target.account, period.id(), reset, now)? {
                    continue;
                }
                let own = *sid == target.sid;
                // A root has no producer card. It can still receive this system
                // fact via the same next-request/SDK tool-batch inbox.
                tx.execute(
                    "INSERT INTO team_fact(producer,body,owner_fallback,kind,actor,recipient)
                    VALUES (?1,?2,0,'quota_notice','harness',?3)",
                    (&producer, if own { &own_text } else { &branch_text }, sid),
                )?;
                let fact = tx.last_insert_rowid();
                let reading = window.reading();
                let message = if own { reading } else { format!("a direct branch: {reading}") };
                let mut warning = high_warning(&target, window, &message);
                if producer.is_none() && own && waits {
                    // Capture the actual recipient and cursor; a pending (unread)
                    // notice must not mark a completed task as quota-paused.
                    warning["wrap_fact"] = json!(fact);
                    warning["wrap_run"] = json!(active_run(tx, sid)?);
                }
                let recipient = Target { sid: sid.clone(), ..target.clone() };
                let (id, _) = notification(&recipient, period.notice(), reset, "");
                append_warning(tx, sid, &format!("evt_{id}"), now, &warning)?;
            }
            Ok(())
        })?)
    })
}

/// A fact can wait in the inbox for long, so it says when it was true.
fn at_that_time(whose: &str, window: Window) -> String {
    let Window { period, used, reset } = window;
    let (name, reset_at) = (period.name(), harness_types::clock::utc_iso(reset));
    format!("[Harness] Quota notice: when this notice was made, the {name} of {whose} was {used:.1}% used and expected to reset at {reset_at} (UTC).")
}

fn own_text(branch: &Branch<'_>, window: Window) -> String {
    if branch.switch && branch.running {
        return persistent::SWITCH_NOTICE.to_owned();
    }
    let what_to_do = match window.period {
        Period::Week => "Update the ledger and go on. No pause is planned.",
        Period::FiveHour if branch.running => CHILD_WRAP,
        Period::FiveHour => "No turn is running, and none is started for this notice.",
    };
    format!("{} {what_to_do}", at_that_time("this session", window))
}

fn has_wait(c: &Connection, target: &Target) -> rusqlite::Result<bool> {
    let sql = "SELECT EXISTS(SELECT 1 FROM quota_wait WHERE session_id=?1 AND account=?2)";
    c.query_row(sql, (&target.sid, &target.account), |r| r.get(0))
}

pub(super) fn release(store: &Store, due: Vec<(Target, i64)>, now: i64) -> Result<()> {
    // Exact recorded waits, not notices or a timestamp heuristic. Includes a
    // grandchild's direct rejection even if its lead uses a different account.
    let mut groups = BTreeMap::<(String, QuotaAccount), Vec<(Target, i64)>>::new();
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
        store.write_with(move |tx, _| release_team(tx, &root, &waits, now))?;
    }
    Ok(())
}

/// Ends the waits of one team with one wake of its root.
fn release_team(tx: &Transaction<'_>, root: &str, waits: &[(Target, i64)], now: i64) -> StoreResult<()> {
    if !enabled(tx)? || harness_store::job_notifications::job_wakes_paused_for_quota(tx, root)? {
        return Ok(());
    }
    let own = waits.iter().any(|(target, _)| target.sid == root);
    // The direct branches that still have work, by id, with their names.
    let mut branches = BTreeMap::<String, String>::new();
    let mut paused = Vec::new();
    let mut trigger: Option<(&Target, i64)> = None;
    for (target, reset) in waits {
        let taken = tx.execute(
            "DELETE FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms=?3",
            (&target.sid, &target.account, reset),
        )?;
        if taken == 0 {
            continue;
        }
        if target.sid == root {
            trigger = Some((target, *reset));
            // Ordinary children have a wrap-up notice but no individual wait.
            paused = paused_subagents(tx, target, *reset, true)?;
            branches.extend(take_retried_branches(tx, target)?);
        } else if let Some((id, label)) = affected_branch(tx, &target.sid)? {
            branches.insert(id, label);
            if trigger.is_none_or(|(_, old)| *reset > old) {
                trigger = Some((target, *reset));
            }
        }
    }
    if branches.is_empty() && !own {
        return Ok(());
    }
    let Some((trigger, reset)) = trigger else {
        return Ok(());
    };
    let mut summary = RESUME.to_owned();
    if !branches.is_empty() {
        let names = branches.iter().map(|(id, label)| format!("{label} ({id})")).collect::<Vec<_>>().join(", ");
        summary.push_str(&format!("\nYour branches that were affected: {names}. Resume with the subagent tool only those that still have work; a lead then takes care of its own members. Do not change their route."));
    }
    append_paused_subagents(&mut summary, &paused);
    let target = Target { sid: root.to_owned(), ..trigger.clone() };
    let (id, mut payload) = notification(&target, "quota.resume", reset, &summary);
    if !branches.is_empty() {
        payload["team_branches"] = json!(branches);
    }
    harness_store::enqueue_job_notification_in_tx(tx, &id, root, "quota.resume", &payload.to_string(), now)?;
    Ok(())
}

/// The branches of an earlier wake that failed because the root itself was refused. They go with the next wake.
fn take_retried_branches(tx: &Transaction<'_>, root: &Target) -> StoreResult<Vec<(String, String)>> {
    let mut q = tx.prepare(
        "SELECT DISTINCT c.child,COALESCE(c.label,c.child)
        FROM job_notification n JOIN json_each(n.payload,'$.team_branches') b
        JOIN team_cards c ON c.child=b.key AND c.owner=?1
        WHERE n.session_id=?1 AND n.kind='quota.resume'
        AND json_extract(n.payload,'$.team_retry_account')=?2
        AND c.state<>'cancelled' AND c.card_state<>'accepted'
        AND (c.kind NOT IN ('one_shot','review') OR c.state<>'succeeded')",
    )?;
    let rows = q.query_map((&root.sid, &root.account), |r| Ok((r.get(0)?, r.get(1)?)))?;
    let branches = rows.collect::<rusqlite::Result<_>>()?;
    // Atomically consume the carried branches with the wait.
    tx.execute(
        "UPDATE job_notification SET payload=json_remove(payload,'$.team_retry_account')
        WHERE session_id=?1 AND kind='quota.resume' AND json_extract(payload,'$.team_retry_account')=?2",
        (&root.sid, &root.account),
    )?;
    Ok(branches)
}

/// The direct branch of the root that has to be resumed for this member: its lead, or the member itself.
/// A finished one-shot or review has no work left. A lead that awaits verification can recover a member.
fn affected_branch(tx: &Transaction<'_>, member: &str) -> StoreResult<Option<(String, String)>> {
    let found: Option<(String, Option<String>, Option<String>, String)> = tx
        .query_row(
            "SELECT c.owner,lead.child,COALESCE(lead.label,lead.child),
            COALESCE(c.label,c.child) FROM team_cards c LEFT JOIN team_cards lead ON lead.child=c.owner
            LEFT JOIN team_residents resident ON resident.child=c.child
            WHERE c.child=?1 AND c.state<>'cancelled' AND c.card_state<>'accepted'
            AND (c.kind='lead' OR (c.kind='resident' AND resident.phase<>'released')
                OR (c.kind IN ('one_shot','review') AND c.state<>'succeeded'))
            AND (lead.child IS NULL OR (lead.state<>'cancelled' AND lead.card_state<>'accepted'))",
            [member],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((owner, lead, lead_label, label)) = found else { return Ok(None) };
    let (Some(lead), Some(lead_label)) = (lead, lead_label) else { return Ok(Some((member.to_owned(), label))) };
    let detail = format!("[Harness] The quota is back. Check the report of the member {label} ({member}). If it still has work, resume it with the subagent tool on the same route.");
    tx.execute(
        "INSERT INTO team_fact(producer,body,owner_fallback,kind,actor,recipient)
        VALUES (?1,?2,0,'quota_resume','harness',?3)",
        (member, detail, &owner),
    )?;
    Ok(Some((lead, lead_label)))
}

pub(super) fn wait_at(store: &Store, sid: &str, account: &QuotaAccount) -> Result<Option<i64>> {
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
    if !matches!(status, "interrupted" | "succeeded" | "waiting") || !is_member(store, sid)? {
        return Ok(());
    }
    let sid = sid.to_owned();
    Ok(store.write_with(move |tx, _| {
        tx.execute("DELETE FROM quota_wait WHERE session_id=?1", [&sid])?;
        Ok(())
    })?)
}
