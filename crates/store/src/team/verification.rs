//! Host receipts and owner decisions. A job id, not the child session id, identifies an attempt.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamAcceptance {
    NamedTest {
        #[serde(default)]
        command: String,
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exact_pytest: Option<ExactPytest>,
    },
    Judgment {
        criterion: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExactPytest {
    pub targets: Vec<String>,
    pub proof_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frozen_fixtures: Vec<(String, String)>,
}

fn invalid(s: &str) -> StoreError {
    StoreError::InvalidArgument(s.to_owned())
}

// A resident keeps the card and cursor, not the previous job's evidence.
pub(crate) fn rebind(tx: &Transaction<'_>, job: &BackgroundSubagentJob) -> Result<(), StoreError> {
    // A new attempt on a lead card awaiting verification or rework inherits
    // residents, even when the previous job succeeded.
    tx.execute("UPDATE team_card SET resident_owner_job=?3 WHERE kind='resident' AND resident_owner_job=(
        SELECT job_id FROM team_cards WHERE child=?1 AND owner=?2 AND kind='lead' AND state<>'cancelled' AND card_state<>'accepted')",
        (&job.child,&job.parent,&job.id))?;
    tx.execute("UPDATE team_card SET job_id=?2,accepted_read=NULL,check_number=0,check_exit=NULL,
        through_seq=CASE WHEN kind='one_shot' THEN max(through_seq,COALESCE((SELECT max(seq) FROM team_fact),0)) ELSE through_seq END
        WHERE child=?1 AND EXISTS (SELECT 1 FROM team_cards WHERE child=?1 AND owner=?3 AND (kind='resident' OR card_state<>'accepted'))",
        (&job.child,&job.id,&job.parent))?;
    Ok(())
}

pub fn owner_for_card(conn: &Connection, child: &str) -> Result<Option<String>, StoreError> {
    Ok(conn.query_row_cached("SELECT owner FROM team_cards WHERE child=?1", [child], |r| r.get(0)).optional()?)
}

pub fn resolve_card(conn: &Connection, team: &str, selector: &str, actor: &str) -> Result<Option<String>, StoreError> {
    // Display names are unique only under a parent. Resolve in the caller's own team scope;
    // an explicit session id still names any card on the board unambiguously.
    let mut stmt = conn.prepare(
        "SELECT child, CASE WHEN child=?2 THEN 0 WHEN owner=?3 THEN 1
            WHEN owner=(SELECT owner FROM team_cards WHERE child=?3) THEN 2 ELSE 3 END AS priority
        FROM team_cards WHERE team=?1 AND (child=?2 OR label=?2 COLLATE NOCASE) ORDER BY priority LIMIT 2",
    )?;
    let mut rows = stmt.query((team, selector, actor))?;
    let Some(first) = rows.next()? else { return Ok(None) };
    let id: String = first.get(0)?;
    let priority: i32 = first.get(1)?;
    if let Some(second) = rows.next()? {
        if second.get::<_, i32>(1)? == priority {
            return Err(invalid("Several cards have that name; use the child id from team.read"));
        }
    }
    Ok(Some(id))
}

pub fn resolve_owner_card(conn: &Connection, owner: &str, selector: &str) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT child FROM team_cards WHERE owner=?1 AND (child=?2 OR label=?2 COLLATE NOCASE)
        ORDER BY (child=?2) DESC,admitted DESC LIMIT 1",
            (owner, selector),
            |r| r.get(0),
        )
        .optional()?)
}

pub fn resolve_for_actor(
    conn: &Connection,
    actor: &str,
    root: bool,
    selector: Option<&str>,
) -> Result<String, StoreError> {
    if root {
        resolve_owner_card(conn, actor, selector.ok_or_else(|| invalid("Choose a card name from team.read"))?)?
    } else {
        let board = team_for_child(conn, actor)?.ok_or_else(|| invalid("No active team card"))?;
        match selector {
            None => Some(actor.to_owned()),
            Some(name) => resolve_card(conn, &board, name, actor)?,
        }
    }
    .ok_or_else(|| invalid("Choose a card name from team.read"))
}

pub fn named_check(conn: &Connection, child: &str, job: &str) -> Result<Option<(String, String)>, StoreError> {
    Ok(conn.query_row("SELECT json_extract(acceptance,'$.command'),json_extract(acceptance,'$.cwd')
        FROM team_cards WHERE child=?1 AND job_id=?2 AND state='running' AND json_extract(acceptance,'$.kind')='named_test'
          AND json_extract(acceptance,'$.exact_pytest') IS NULL",
        (child,job),|r|Ok((r.get(0)?,r.get(1)?))).optional()?)
}

pub fn exact_check(conn: &Connection, child: &str, job: &str) -> Result<Option<(String, ExactPytest)>, StoreError> {
    let row: Option<(String, String)> = conn.query_row("SELECT json_extract(acceptance,'$.cwd'),json_extract(acceptance,'$.exact_pytest')
        FROM team_cards WHERE child=?1 AND job_id=?2 AND state='running' AND json_extract(acceptance,'$.kind')='named_test'
          AND json_type(acceptance,'$.exact_pytest')='object'", (child,job), |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(cwd, raw)| {
        serde_json::from_str(&raw).map(|spec| (cwd, spec)).map_err(|_| invalid("invalid frozen exact pytest card"))
    })
    .transpose()
}

pub fn needs_exact_pytest(conn: &Connection, child: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM team_card WHERE child=?1
        AND json_extract(acceptance,'$.kind')='named_test' AND json_type(acceptance,'$.exact_pytest')='object')",
        [child],
        |r| r.get(0),
    )?)
}

#[derive(Clone, Debug)]
pub struct CheckTicket {
    job: String,
    number: i64,
}

pub fn begin_check(
    tx: &Transaction<'_>,
    child: &str,
    job: &str,
    command: &str,
    cwd: &str,
) -> Result<Option<CheckTicket>, StoreError> {
    let number = tx
        .query_row(
            "UPDATE team_card SET check_number=check_number+1,check_exit=NULL
        WHERE child=?1 AND job_id=?2 AND EXISTS (SELECT 1 FROM job WHERE id=?2 AND state='running')
          AND json_extract(acceptance,'$.kind')='named_test' AND json_extract(acceptance,'$.command')=?3
          AND json_extract(acceptance,'$.exact_pytest') IS NULL
          AND json_extract(acceptance,'$.cwd')=?4 RETURNING check_number",
            (child, job, command, cwd),
            |r| r.get(0),
        )
        .optional()?;
    Ok(number.map(|number| CheckTicket { job: job.into(), number }))
}

pub fn begin_exact_check(tx: &Transaction<'_>, child: &str, job: &str) -> Result<Option<CheckTicket>, StoreError> {
    let number = tx
        .query_row(
            "UPDATE team_card SET check_number=check_number+1,check_exit=NULL
        WHERE child=?1 AND job_id=?2 AND EXISTS (SELECT 1 FROM job WHERE id=?2 AND state='running')
          AND json_extract(acceptance,'$.kind')='named_test' AND json_type(acceptance,'$.exact_pytest')='object'
          RETURNING check_number",
            (child, job),
            |r| r.get(0),
        )
        .optional()?;
    Ok(number.map(|number| CheckTicket { job: job.to_owned(), number }))
}

fn exact_candidate_key(job: &str) -> String {
    format!("team_exact_check:{job}")
}

/// A green exact test is only a candidate; the supervisor must re-check the
/// scoped receipt just before settling this very ticket.
pub fn save_exact_candidate(tx: &Transaction<'_>, ticket: &CheckTicket, receipt: &str) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO meta(key,value_json) SELECT ?1,json_object('number',?2,'receipt',?3)
        WHERE EXISTS(SELECT 1 FROM team_card c JOIN job j ON j.id=c.job_id
            WHERE c.job_id=?4 AND c.check_number=?2 AND j.state='running'
            AND json_type(c.acceptance,'$.exact_pytest')='object')
        ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
        (exact_candidate_key(&ticket.job), ticket.number, receipt, &ticket.job),
    )?;
    Ok(())
}

pub fn exact_candidate(conn: &Connection, child: &str, job: &str) -> Result<Option<(CheckTicket, String)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT c.check_number,json_extract(m.value_json,'$.receipt') FROM team_card c JOIN meta m ON m.key=?3
        JOIN job j ON j.id=c.job_id WHERE c.child=?1 AND c.job_id=?2 AND j.state='running'
        AND c.check_number=json_extract(m.value_json,'$.number') AND json_type(c.acceptance,'$.exact_pytest')='object'",
            (child, job, exact_candidate_key(job)),
            |r| Ok((CheckTicket { job: job.to_owned(), number: r.get(0)? }, r.get(1)?)),
        )
        .optional()?)
}

// A superseded attempt or overlapping older check cannot overwrite a newer receipt.
pub fn finish_check(tx: &Transaction<'_>, ticket: &CheckTicket, exit: Option<i32>) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE team_card SET check_exit=?3 WHERE job_id=?1 AND check_number=?2
        AND EXISTS (SELECT 1 FROM job WHERE id=?1 AND state='running')",
        (&ticket.job, ticket.number, exit),
    )?;
    Ok(())
}

pub fn record_write(tx: &Transaction<'_>, child: &str, job: &str) -> Result<(), StoreError> {
    tx.execute("UPDATE team_card SET check_number=check_number+1,check_exit=NULL WHERE child=?1 AND job_id=?2 AND check_number>0",
        (child,job))?;
    Ok(())
}

pub fn has_green_check(conn: &Connection, child: &str, job: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM team_card WHERE child=?1 AND job_id=?2 AND check_exit=0)",
        (child, job),
        |r| r.get(0),
    )?)
}

pub fn register_read(tx: &Transaction<'_>, child: &str, job: &str, seq: i64) -> Result<bool, StoreError> {
    Ok(tx.execute(
        "INSERT INTO team_artifact(job_id,read_seq)
        SELECT ?2,?3 FROM team_cards c JOIN event e ON e.stream_id=c.child AND e.seq=?3
        WHERE c.child=?1 AND c.job_id=?2 AND c.state='running' AND e.type='tool.state'
        AND json_extract(e.payload_json,'$.name')='read' AND json_extract(e.payload_json,'$.state')='completed'
        AND (json_type(e.payload_json,'$.output')='text' OR json_type(e.payload_json,'$.meta.path')='text')
        ON CONFLICT(job_id,read_seq) DO UPDATE SET read_seq=excluded.read_seq",
        (child, job, seq),
    )? != 0)
}

fn handle_seq(child: &str, handle: &str) -> Option<i64> {
    let seq = handle.strip_prefix('e')?.split_once('-')?.0.parse().ok()?;
    (handle == evidence_handle(child, seq)).then_some(seq)
}

// Dereference the host's actual completed read. No copy of the document is stored on the board.
pub fn read_artifact(conn: &Connection, actor: &str, child: &str, handle: &str) -> Result<Value, StoreError> {
    let seq = handle_seq(child, handle).ok_or_else(|| invalid("Use the artifact handle from this card"))?;
    conn.query_row(
        "SELECT json_extract(e.payload_json,'$.meta.path'),json_extract(e.payload_json,'$.output'),
        coalesce(json_extract(e.payload_json,'$.output_truncated'),0) FROM team_cards c
        JOIN team_artifact a ON a.job_id=c.job_id JOIN event e ON e.stream_id=c.child AND e.seq=a.read_seq
        WHERE c.child=?1 AND (c.owner=?2 OR c.child=?2) AND a.read_seq=?3
        AND (json_type(e.payload_json,'$.output')='text' OR json_type(e.payload_json,'$.meta.path')='text')",
        (child, actor, seq),
        |r| {
            Ok(json!({"evidence":handle,"path":r.get::<_,Option<String>>(0)?,
            "output":r.get::<_,Option<String>>(1)?,"output_truncated":r.get::<_,bool>(2)?}))
        },
    )
    .optional()?
    .ok_or_else(|| invalid("No readable artifact for this handle on the current job"))
}

fn once(tx: &Transaction<'_>, child: &str, gap: &str) -> Result<bool, StoreError> {
    Ok(tx.execute("INSERT OR IGNORE INTO team_reminder(child,gap) VALUES (?1,?2)", (child, gap))? != 0)
}

pub fn lead_has_pending_members(conn: &Connection, lead: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM team_member_pending WHERE owner=?1)", [lead], |r| r.get(0))?)
}

pub fn accept(tx: &Transaction<'_>, actor: &str, child: &str, handle: &str) -> Result<Value, StoreError> {
    let (owner, job, state, kind, criterion, role): (String, String, String, Option<String>, String, TeamKind) = tx
        .query_row(
            "SELECT owner,job_id,card_state,json_extract(acceptance,'$.kind'),
           coalesce(json_extract(acceptance,'$.criterion'),task),kind FROM team_cards WHERE child=?1",
            [child],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?
        .ok_or_else(|| invalid("Unknown card"))?;
    if child == actor || owner != actor {
        return Err(invalid("Only the direct owner can accept this card"));
    }
    if kind.as_deref() == Some("named_test") {
        return Err(invalid("Named tests are accepted from host process results only"));
    }
    if role == TeamKind::Lead && lead_has_pending_members(tx, child)? {
        return Err(invalid("The lead still has running members or unprocessed member reports"));
    }
    if state != "ready_to_verify" {
        return Err(invalid("The current job is not ready to verify"));
    }
    let read = handle_seq(child, handle);
    let valid: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM team_artifact WHERE job_id=?1 AND read_seq=?2)",
        (&job, read),
        |r| r.get(0),
    )?;
    if !valid {
        // Returning a normal negative verdict persists the one-time advisory; it is not an approval protocol.
        let reminder = once(tx, child, "accept:judgment")?.then(|| {
            format!("The run of card {child} has ended, but nothing shows yet that {criterion} passed. Check it before you mark it as passed; otherwise leave it open.")
        });
        return Ok(
            json!({"child":child,"accepted":false,"reason":"Cite a readable artifact handle from the current job","reminder":reminder}),
        );
    }
    tx.execute("UPDATE team_card SET accepted_read=?2 WHERE child=?1", (child, read))?;
    Ok(json!({"child":child,"accepted":true,"evidence":handle}))
}

pub fn ask(tx: &Transaction<'_>, actor: &str, child: &str, owner: &str, text: &str) -> Result<Value, StoreError> {
    if text.trim().is_empty() || actor == owner {
        return Err(invalid("Ask a different named owner a nonempty question"));
    }
    let (team, direct): (String, String) = tx
        .query_row("SELECT team,owner FROM team_cards WHERE child=?1", [child], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or_else(|| invalid("Unknown card"))?;
    if actor != direct && actor != child {
        return Err(invalid("Ask on your card or one you own"));
    }
    if owner != direct
        && !tx.query_row("SELECT EXISTS(SELECT 1 FROM team_cards WHERE team=?1 AND child=?2)", (&team, owner), |r| {
            r.get::<_, bool>(0)
        })?
    {
        return Err(invalid("The question owner must be on this board"));
    }
    let id: i64 = tx.query_row(
        "INSERT INTO team_fact(producer,kind,actor,recipient,body,owner_fallback)
        VALUES (?1,'question',?2,?3,?4,0) RETURNING seq",
        (child, actor, owner, text),
        |r| r.get(0),
    )?;
    Ok(json!({"child":child,"id":id,"owner":owner}))
}

pub fn decide(tx: &Transaction<'_>, actor: &str, question: i64, text: &str) -> Result<Value, StoreError> {
    if text.trim().is_empty() {
        return Err(invalid("A decision needs text"));
    }
    let (child, asker, owner, closed): (String, String, String, bool) = tx
        .query_row(
            "SELECT producer,actor,recipient,EXISTS(SELECT 1 FROM team_fact WHERE question=q.seq)
           FROM team_fact q WHERE q.seq=?1 AND q.kind='question'",
            [question],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| invalid("Unknown question"))?;
    if actor != owner {
        return Err(invalid("Only the named question owner may decide"));
    }
    if closed {
        return Err(invalid("This question is already decided"));
    }
    let seq: i64 = tx.query_row(
        "INSERT INTO team_fact(producer,kind,actor,recipient,body,owner_fallback,question)
        VALUES (?1,'decision',?2,?3,?4,0,?5) RETURNING seq",
        (&child, actor, &asker, text, question),
        |r| r.get(0),
    )?;
    Ok(json!({"card":child,"question":question,"seq":seq,"recipient":asker}))
}

pub(super) fn extend_card(conn: &Connection, card: &mut Value) -> Result<(), StoreError> {
    let child = card["child"].as_str().expect("host card");
    let (owner, state, acc, job, resident): (String, String, Option<String>, String, Option<String>) = conn
        .query_row_cached(
            "SELECT owner,
                CASE WHEN state='succeeded' AND card_state<>'accepted'
                      AND (SELECT json_extract(result_json,'$.status') FROM job WHERE id=team_cards.job_id)='waiting'
                     THEN 'waiting' ELSE card_state END,
                acceptance,job_id,(SELECT phase FROM team_residents r WHERE r.child=team_cards.child)
             FROM team_cards WHERE child=?1",
            [child],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
    let mut s=conn.prepare_cached("SELECT a.read_seq FROM team_artifact a JOIN team_card c ON c.job_id=a.job_id WHERE a.job_id=?1
        AND (a.read_seq=c.accepted_read OR EXISTS (SELECT 1 FROM team_fact f WHERE f.producer=c.child AND f.evidence_seq=a.read_seq)) ORDER BY a.read_seq")?;
    let artifacts = s.query_map([&job], |r| Ok(evidence_handle(child, r.get(0)?)))?.collect::<Result<Vec<_>, _>>()?;
    let mut q = conn.prepare_cached(
        "SELECT q.seq,q.actor,q.recipient,q.body,d.body FROM team_fact q LEFT JOIN team_fact d ON d.question=q.seq
        WHERE q.producer=?1 AND q.kind='question' ORDER BY q.seq",
    )?;
    let questions = q
        .query_map([child], |r| {
            Ok(json!({"id":r.get::<_,i64>(0)?,"asker":r.get::<_,String>(1)?,
        "owner":r.get::<_,String>(2)?,"text":r.get::<_,String>(3)?,"decision":r.get::<_,Option<String>>(4)?}))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    card["questions"] = json!(questions);
    card["open_questions"] = json!(questions.iter().filter(|q| q["decision"].is_null()).collect::<Vec<_>>());
    card["artifacts"] = json!(artifacts);
    card["owner"] = json!(owner);
    if let Some(phase) = resident {
        card["resident_phase"] = json!(phase);
    }
    card["card_state"] = json!(state);
    card["acceptance"] = match acc {
        Some(raw) => {
            let mut acceptance: Value =
                serde_json::from_str(&raw).map_err(|_| invalid("Invalid stored card acceptance"))?;
            if let Some(spec) = acceptance.get_mut("exact_pytest").and_then(Value::as_object_mut) {
                spec.remove("frozen_fixtures"); // internal stamps never repeat in the model's card view
            }
            acceptance
        }
        None => json!({"kind":"judgment","criterion":card["task"]}),
    };
    Ok(())
}

// No polling or wakes: these ride the completion notice already going to the direct owner.
pub(super) fn settlement_reminders(tx: &Transaction<'_>, job: &str, payload: &mut Value) -> Result<(), StoreError> {
    let card: Option<(String, String, String, Option<String>, bool)> = tx
        .query_row(
            "SELECT child,coalesce(label,child),card_state,json_extract(acceptance,'$.command'),
            coalesce(json_type(acceptance,'$.exact_pytest')='object',0) FROM team_cards WHERE job_id=?1",
            [job],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((child, label, state, command, exact)) = card else { return Ok(()) };
    if exact {
        tx.execute("DELETE FROM meta WHERE key=?1", [exact_candidate_key(job)])?;
    }
    // A question ends the run, not the work. Each reminder comes only once, so it waits for the end of the work.
    if payload["status"] == "waiting" {
        return Ok(());
    }
    let mut s=tx.prepare("SELECT d.child,coalesce(d.label,d.child),d.needs_key FROM team_cards d WHERE d.needs_producer=?1 AND d.state='running'
        AND NOT EXISTS (SELECT 1 FROM team_fact f WHERE f.kind='fact' AND NOT f.owner_fallback AND f.evidence_seq IS NOT NULL AND f.producer=?1 AND f.contract_key=d.needs_key)")?;
    let waiting = s
        .query_map([&child], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut reminders = Vec::new();
    for (recipient, name, key) in waiting {
        if once(tx, &child, &format!("submit:{recipient}"))? {
            reminders.push(format!("Card {name} is waiting for your {key}. Add the interface or the test evidence; if it is not ready, say clearly that it is blocked."));
        }
    }
    if let Some(cmd) = command.filter(|_| state == "needs_work") {
        if once(tx, &child, "accept:named_test")? {
            reminders.push(if exact {
                format!("The run of card {label} has ended, but there is no strict pytest receipt for the current version; check it again with the frozen test options.")
            } else {
                format!("The run of card {label} has ended, but nothing shows yet that {cmd} passed. Check it before you mark it as passed; otherwise leave it open.")
            });
        }
    }
    if !reminders.is_empty() {
        payload["output"] =
            json!(format!("{}\n[Team] {}", payload["output"].as_str().unwrap_or(""), reminders.join("\n")));
    }
    Ok(())
}
