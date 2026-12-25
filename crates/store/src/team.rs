//! Ultra cards. A card is admitted with its job, not when a model proposes it.
use crate::{job_notifications::BackgroundSubagentJob, CachedSql, StoreError};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

mod usage;
pub use usage::usage_by_tier;
mod verification;
pub use verification::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TeamNeed {
    pub producer: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamKind {
    Lead,
    #[default]
    OneShot,
    Resident,
    Review,
}

impl TeamKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::OneShot => "one_shot",
            Self::Resident => "resident",
            Self::Review => "review",
        }
    }
}

impl rusqlite::types::FromSql for TeamKind {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        use serde::de::value::{Error, StrDeserializer};
        Self::deserialize(StrDeserializer::<Error>::new(value.as_str()?))
            .map_err(|e| rusqlite::types::FromSqlError::Other(Box::new(e)))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TeamCardSpec {
    #[serde(default)]
    pub acceptance: Option<TeamAcceptance>,
    pub task: String,
    pub needs: Option<TeamNeed>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TeamOffer {
    pub through: i64,
    pub text: String,
}

pub(crate) fn bind(
    tx: &Transaction<'_>,
    job: &BackgroundSubagentJob,
    card: &TeamCardSpec,
    kind: TeamKind,
) -> Result<(), StoreError> {
    // A lead dispatches in its own turn, but its members belong to the original board.
    let board = team_for_child(tx, &job.parent)?.unwrap_or_else(|| job.origin_run.clone());
    let mut producer = None;
    let mut key = None;
    let mut paths = BTreeMap::new();
    if let Some(need) = &card.needs {
        let id: Option<String> = tx
            .query_row(
                "SELECT child FROM team_cards WHERE team=?1 AND owner=?2 AND (child=?3 OR label=?3 COLLATE NOCASE)
             ORDER BY (child=?3) DESC LIMIT 1",
                (&board, &job.parent, &need.producer),
                |r| r.get(0),
            )
            .optional()?;
        producer = Some(id.ok_or_else(|| {
            StoreError::InvalidArgument(format!(
                "No producer named '{}' on this board; choose a producer from team.read",
                need.producer
            ))
        })?);
        key = Some(need.key.as_str());
        for path in &need.paths {
            paths.insert(crate::file_changes::normalize_workspace_path_key(path)?, path);
        }
        if key.is_some_and(|k| k.trim().is_empty()) {
            return Err(StoreError::InvalidArgument("needs.key cannot be empty".into()));
        }
    }
    let resident_owner_job: Option<String> = if kind == TeamKind::Resident {
        Some(
            tx.query_row(
                "SELECT job_id FROM team_cards WHERE child=?1 AND kind='lead' AND state='running'",
                [&job.parent],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::InvalidArgument("Only an active lead can dispatch a resident".into()))?,
        )
    } else {
        None
    };
    tx.execute("INSERT INTO team_card(child,job_id,task,needs_producer,needs_key,board_run,acceptance,kind,needs_paths,resident_owner_job)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        (&job.child, &job.id, &card.task, producer, key, &board, card.acceptance.as_ref().map(|a| json!(a).to_string()),
         kind.as_str(), (!paths.is_empty()).then(|| json!(paths).to_string()), resident_owner_job))?;
    Ok(())
}

/// Called in the applied file.change transaction. No prepared/aborted write can reach the inbox.
pub(crate) fn notice_applied_change(
    tx: &Transaction<'_>,
    producer: &str,
    path_key: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<(), StoreError> {
    if before == after {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO team_fact(producer,contract_key,body,owner_fallback,kind,recipient)
         SELECT ?1,c.needs_key,json_object('path',p.value,'version',substr(?3,1,12)),0,'contract_changed',c.child
         FROM team_card c JOIN job j ON j.id=c.job_id JOIN json_each(c.needs_paths) p ON p.key=?2
         WHERE c.needs_producer=?1 AND c.needs_paths IS NOT NULL AND
           ((c.kind<>'resident' AND j.state='running')
              OR EXISTS(SELECT 1 FROM team_residents r WHERE r.child=c.child AND r.phase<>'released'))",
        (producer, path_key, after),
    )?;
    Ok(())
}

pub fn resident_phase(conn: &Connection, child: &str) -> Result<Option<String>, StoreError> {
    Ok(conn.query_row_cached("SELECT phase FROM team_residents WHERE child=?1", [child], |r| r.get(0)).optional()?)
}

pub fn kind_for_card(conn: &Connection, child: &str) -> Result<Option<TeamKind>, StoreError> {
    Ok(conn.query_row_cached("SELECT kind FROM team_card WHERE child=?1", [child], |r| r.get(0)).optional()?)
}

pub fn team_for_child(conn: &Connection, child: &str) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row_cached("SELECT team FROM team_cards WHERE child=?1 AND state='running'", [child], |r| r.get(0))
        .optional()?)
}

pub fn evidence_handle(child: &str, seq: i64) -> String {
    let tag = blake3::hash(child.as_bytes()).to_hex();
    format!("e{seq}-{}", &tag.as_str()[..8])
}

fn evidence(child: &str, seq: Option<i64>) -> String {
    seq.map_or_else(|| "no evidence attached".into(), |n| evidence_handle(child, n))
}

// Only an unfinished consumer can receive a new SDK delivery.
fn declared_keys(conn: &Connection, producer: &str) -> Result<Vec<String>, StoreError> {
    let mut q = conn.prepare_cached("SELECT DISTINCT needs_key FROM team_cards WHERE needs_producer=?1 AND
        ((kind<>'resident' AND state='running') OR EXISTS(SELECT 1 FROM team_residents r WHERE r.child=team_cards.child AND r.phase<>'released'))
        ORDER BY needs_key")?;
    let keys = q.query_map([producer], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(keys)
}

/// The caller resolves a cited handle against model-visible tool results in this child's stream.
/// No handle means no evidence; the store never guesses which result supports a fact.
pub fn post_fact(
    tx: &Transaction<'_>,
    child: &str,
    key: Option<&str>,
    text: &str,
    evidence_seq: Option<i64>,
) -> Result<Value, StoreError> {
    if text.trim().is_empty() {
        return Err(StoreError::InvalidArgument("post_fact requires text".into()));
    }
    if team_for_child(tx, child)?.is_none() {
        return Err(StoreError::InvalidArgument("post_fact requires a running team card".into()));
    }
    let keys = declared_keys(tx, child)?;
    let key = key.or_else(|| if keys.len() == 1 { Some(keys[0].as_str()) } else { None });
    let matched = key.is_some_and(|k| keys.iter().any(|known| k == known));
    let seq: i64 = tx.query_row(
        "INSERT INTO team_fact(producer,contract_key,body,evidence_seq,owner_fallback) VALUES (?1,?2,?3,?4,?5) RETURNING seq",
        (child,key,text,evidence_seq,!matched), |r| r.get(0))?;
    Ok(json!({"seq":seq,"key":key,"route":if matched {"contract"} else {"direct_owner"},
        "evidence":evidence(child,evidence_seq)}))
}

/// Unmatched publications ride the existing completion notice to the direct owner, not another wake.
pub(crate) fn add_owner_notice(tx: &Transaction<'_>, job: &str, payload: &mut Value) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(
        "SELECT f.contract_key,f.body,f.evidence_seq,c.child FROM team_card c JOIN team_fact f
        ON f.producer=c.child WHERE c.job_id=?1 AND f.kind='fact' AND f.owner_fallback ORDER BY f.seq",
    )?;
    let facts = stmt
        .query_map([job], |r| {
            Ok(json!({"key":r.get::<_,Option<String>>(0)?,
        "text":r.get::<_,String>(1)?, "evidence":evidence(&r.get::<_,String>(3)?,r.get(2)?)}))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if !facts.is_empty() {
        let summary = payload["summary"].as_str().unwrap_or("");
        payload["summary"] = json!(format!("{summary}\n[Team] {} unmatched fact(s) routed to you.", facts.len()));
        // A newer Ultra turn can already have its own board when the older child reports.
        let output = payload["output"].as_str().unwrap_or("");
        payload["output"] = json!(format!("{output}\n[Team: direct owner] {}", Value::Array(facts)));
    }
    settlement_reminders(tx, job, payload)?;
    Ok(())
}

pub fn read_root(conn: &Connection, root: &str, active_run: &str) -> Result<Value, StoreError> {
    let team: Option<String> = conn
        .query_row_cached(
            "SELECT team FROM team_cards WHERE owner=?1
        ORDER BY (team=?2) DESC, admitted DESC LIMIT 1",
            (root, active_run),
            |r| r.get(0),
        )
        .optional()?;
    match team {
        Some(team) => {
            let mut board = read_board(conn, &team, root)?;
            board["active"] = json!(team == active_run);
            Ok(board)
        }
        None => Ok(json!({"active":false,"cards":[],"facts":[],"publishes":[]})),
    }
}

pub fn read_board(conn: &Connection, team: &str, recipient: &str) -> Result<Value, StoreError> {
    let mut cards = conn.prepare_cached("SELECT child,label,task,state,needs_producer,needs_key,kind,needs_paths FROM team_cards
        WHERE team=?1 AND (owner=?2 OR child=?2 OR child=(SELECT needs_producer FROM team_card WHERE child=?2)
          OR (kind='resident' AND owner IN (SELECT child FROM team_cards WHERE owner=?2 AND kind='lead' AND team=?1))
          OR EXISTS (SELECT 1 FROM team_fact q WHERE q.kind='question' AND q.producer=team_cards.child AND q.recipient=?2))
        ORDER BY admitted")?;
    let mut cards = cards
        .query_map((team, recipient), |r| {
            let producer: Option<String> = r.get(4)?;
            let key: Option<String> = r.get(5)?;
            let paths: Option<String> = r.get(7)?;
            let mut need = producer.map(|p| json!({"producer":p,"key":key}));
            if let (Some(need), Some(paths)) = (&mut need, paths) {
                let paths: BTreeMap<String, String> = serde_json::from_str(&paths).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(error))
                })?;
                need["paths"] = json!(paths.into_values().collect::<Vec<_>>());
            }
            Ok(json!({"child":r.get::<_,String>(0)?, "label":r.get::<_,Option<String>>(1)?,
            "task":r.get::<_,String>(2)?,"job_state":r.get::<_,String>(3)?,"kind":r.get::<_,TeamKind>(6)?,
            "needs":need}))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for card in &mut cards {
        extend_card(conn, card)?;
    }
    let mut facts = conn.prepare_cached("SELECT f.seq,c.child,c.label,f.contract_key,f.body,f.evidence_seq,f.owner_fallback,
        (SELECT COUNT(*) FROM team_card d WHERE NOT f.owner_fallback AND d.needs_producer=c.child AND d.needs_key=f.contract_key),
        (SELECT COUNT(*) FROM team_card d WHERE NOT f.owner_fallback AND d.needs_producer=c.child AND d.needs_key=f.contract_key AND d.through_seq>=f.seq)
        FROM team_fact f JOIN team_cards c ON c.child=f.producer WHERE c.team=?1 AND f.kind='fact'
        AND (c.owner=?2 OR c.child=?2 OR EXISTS(SELECT 1 FROM team_card d WHERE d.child=?2 AND
          NOT f.owner_fallback AND d.needs_producer=c.child AND d.needs_key=f.contract_key)) ORDER BY f.seq")?;
    let facts = facts.query_map((team,recipient), |r| Ok(json!({
        "seq":r.get::<_,i64>(0)?, "producer":r.get::<_,String>(1)?, "label":r.get::<_,Option<String>>(2)?,
        "key":r.get::<_,Option<String>>(3)?, "text":r.get::<_,String>(4)?, "evidence":evidence(&r.get::<_,String>(1)?,r.get(5)?),
        "route":if r.get::<_,bool>(6)? {"direct_owner"} else {"contract"},
        "matching_recipients":r.get::<_,i64>(7)?,"sent_recipients":r.get::<_,i64>(8)?
    })))?.collect::<Result<Vec<_>,_>>()?;
    Ok(json!({"team":team,"cards":cards,"facts":facts,"publishes":declared_keys(conn,recipient)?}))
}

/// Offer a page in append order. Reading it does not mean any model request was sent.
pub fn offer(conn: &Connection, child: &str) -> Result<Option<TeamOffer>, StoreError> {
    offer_after(conn, child, 0)
}

/// `offer` for a recipient that already has the updates up to `handed`, but has not confirmed them yet.
pub fn offer_after(conn: &Connection, child: &str, handed: i64) -> Result<Option<TeamOffer>, StoreError> {
    offer_page(conn, child, handed, 8)
}

/// The new window's first request must include every pending directed update, not just one batch.
pub fn offer_window(conn: &Connection, child: &str) -> Result<Option<TeamOffer>, StoreError> {
    offer_page(conn, child, 0, -1)
}

#[derive(Deserialize)]
struct ContractFile {
    path: String,
    version: Option<String>,
}

fn offer_page(conn: &Connection, child: &str, handed: i64, limit: i64) -> Result<Option<TeamOffer>, StoreError> {
    // A card has one immutable producer/key dependency. Extend the normal page
    // through its newest pending notice (and include anything in between), so
    // a burst of discussion cannot delay the notice or be skipped by its receipt.
    let mut stmt = conn.prepare(
        "WITH pending AS (
        SELECT f.seq,p.label,f.contract_key,f.body,f.evidence_seq,f.producer,f.kind,f.actor,f.question
        FROM team_inbox i JOIN team_fact f ON f.seq=i.seq LEFT JOIN team_cards p ON p.child=f.producer
        WHERE i.recipient=?1 AND (NOT EXISTS (SELECT 1 FROM team_card WHERE child=?1) OR
          EXISTS (SELECT 1 FROM team_cards WHERE child=?1 AND state='running'
            AND (kind<>'resident' OR EXISTS(SELECT 1 FROM team_residents r WHERE r.child=?1 AND r.phase<>'released'))))
        AND f.seq>max(?3,COALESCE((SELECT through_seq FROM team_card WHERE child=?1),
            (SELECT through_seq FROM team_owner_cursor WHERE owner=?1),0))
    ), page AS (SELECT seq FROM pending ORDER BY seq LIMIT ?2)
    SELECT * FROM pending WHERE seq <= max(
        COALESCE((SELECT max(seq) FROM page),0),
        COALESCE((SELECT max(seq) FROM pending WHERE kind IN ('contract_changed','quota_notice')),0)
    ) ORDER BY seq",
    )?;
    let mut rows = stmt.query((child, limit, handed))?;
    let mut through = 0;
    let mut items = Vec::new();
    let mut paths = BTreeMap::new();
    let mut notice = None;
    while let Some(row) = rows.next()? {
        through = row.get(0)?;
        let kind: String = row.get(6)?;
        let item = if kind == "contract_changed" {
            let body: String = row.get(3)?;
            let file: ContractFile = serde_json::from_str(&body)?;
            paths.insert(file.path, file.version);
            notice = Some((through, row.get::<_, Option<String>>(1)?, row.get::<_, String>(2)?));
            continue;
        } else if kind == "fact" {
            json!({"from":row.get::<_,Option<String>>(1)?,"key":row.get::<_,String>(2)?,
                "text":row.get::<_,String>(3)?, "evidence":evidence(&row.get::<_,String>(5)?,row.get(4)?)})
        } else {
            json!({"kind":kind,"question":row.get::<_,Option<i64>>(8)?.unwrap_or(through),
                "from":row.get::<_,String>(7)?,"card":row.get::<_,Option<String>>(5)?,"text":row.get::<_,String>(3)?})
        };
        items.push((through, item));
    }
    if let Some((seq, label, key)) = notice {
        let files = paths.into_iter().map(|(path, version)| json!({"path":path,"version":version})).collect::<Vec<_>>();
        items.push((
            seq,
            json!({"kind":"contract_changed","from":label,"key":key,"revision":seq,"files":files,
            "text":"Reread these files before editing code that depends on them."}),
        ));
        items.sort_unstable_by_key(|(seq, _)| *seq);
    }
    let mut text = String::from("[Team updates]");
    for (_, item) in items {
        text.push('\n');
        text.push_str(&item.to_string());
    }
    Ok((through != 0).then_some(TeamOffer { through, text }))
}

pub fn advance(tx: &Transaction<'_>, recipient: &str, through: i64) -> Result<(), StoreError> {
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM team_inbox WHERE recipient=?1 AND seq=?2)",
        (recipient, through),
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    if tx.execute("UPDATE team_card SET through_seq=max(through_seq,?2) WHERE child=?1", (recipient, through))? == 0 {
        tx.execute(
            "INSERT INTO team_owner_cursor(owner,through_seq) VALUES (?1,?2) ON CONFLICT(owner)
            DO UPDATE SET through_seq=max(through_seq,excluded.through_seq)",
            (recipient, through),
        )?;
    }
    Ok(())
}
