//! Offline, single-session backup drill. This command never enters client
//! bootstrap, opens a writer, imports auth/config, or applies a restore.
mod refs;

use harness_runtime::reconstruct_session_context_from_events;
use harness_store::{sql_checksum, Store, StoreError, MIGRATIONS};
use harness_types::SessionId;
use serde::Serialize;
use serde_json::json;
use std::{collections::BTreeMap, fs, io, path::Path};

const USAGE: &str = "Usage: harness backup verify --snapshot-db <checkpointed database copy> --session-id <id>\nKeep blobs/ beside the copy. Offline verification only; no restore.";
const MAX_EVENTS: u64 = 250_000;
const MAX_CHECKPOINTS: usize = 4096;
const MIB: u64 = 1024 * 1024;

#[derive(Default, Serialize)]
struct Counts {
    events: u64,
    checkpoints: usize,
    blobs: usize,
    blob_bytes: u64,
    missing: usize,
    evicted: usize,
    corrupt: usize,
    unreadable: usize,
}

enum Stop {
    Unreadable,
    Partial(&'static str),
}
type Check<T> = Result<T, Stop>;
impl From<StoreError> for Stop {
    fn from(_: StoreError) -> Self {
        Self::Unreadable
    }
}

// A caller supplies the checkpointed copy explicitly. Reject a known live
// home, symlinks and any WAL/rollback sidecars before the immutable open.
// Never create a directory or open a SQLite connection to the source home.
fn snapshot(db: &Path) -> Check<Store> {
    if !fs::symlink_metadata(db).is_ok_and(|m| m.is_file() && !is_link(&m)) {
        return Err(Stop::Unreadable);
    }
    let db = db.canonicalize().map_err(|_| Stop::Unreadable)?;
    if harness_cli::paths::harness_home()
        .ok()
        .and_then(|h| h.join("data/database.sqlite").canonicalize().ok())
        .is_some_and(|live| live == db)
    {
        return Err(Stop::Unreadable);
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = db.as_os_str().to_owned();
        name.push(suffix);
        if !matches!(fs::symlink_metadata(name), Err(e) if e.kind()==io::ErrorKind::NotFound) {
            return Err(Stop::Unreadable);
        }
    }
    let store = Store::open_offline_snapshot(&db)?;
    // Do not run migrations, or claim coverage for an unknown schema.
    let known = store.read_with(|c| {
        let n: usize = c.query_row("SELECT count(*) FROM schema_migration", [], |r| r.get(0))?;
        if n != MIGRATIONS.len() {
            return Ok(false);
        }
        let mut stmt = c.prepare(
            "SELECT EXISTS(SELECT 1 FROM schema_migration WHERE version=?1 AND checksum=?2)",
        )?;
        for m in MIGRATIONS {
            if !stmt.query_row((m.version, sql_checksum(m.sql)), |r| r.get::<_, bool>(0))? {
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    if !known {
        return Err(Stop::Partial("unknown_schema"));
    }
    Ok(store)
}

#[cfg(windows)]
fn is_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
}
#[cfg(not(windows))]
fn is_link(meta: &fs::Metadata) -> bool {
    meta.is_symlink()
}

struct Head {
    last_seq: u64,
    active: Option<String>,
    epoch: u64,
}

fn head(store: &Store, sid: &str) -> Check<Head> {
    let head = store.read_with(|db| {
        Ok(db.query_row(
            "SELECT st.last_seq,s.active_checkpoint_id,s.epoch_no
             FROM session s JOIN stream st ON st.id=s.id
             WHERE s.id=?1 AND s.state<>'deleted'",
            [sid],
            |r| {
                Ok(Head {
                    last_seq: r.get(0)?,
                    active: r.get(1)?,
                    epoch: r.get(2)?,
                })
            },
        )?)
    })?;
    if head.last_seq > MAX_EVENTS {
        return Err(Stop::Partial("budget"));
    }
    // Check physical sizes before any payload or boundary is materialized.
    let (rows, largest, total, replay) = store.read_with(|db| {
        Ok(db.query_row(
            "SELECT count(*),coalesce(max(n),0),coalesce(sum(n),0),
                coalesce(sum(CASE WHEN type NOT IN ('message.part','tool.state','job.changed','context.usage',
                  'usage.recorded','context.bridge_action','file.preflight') THEN n ELSE 0 END),0)
             FROM (SELECT type,octet_length(payload_json)+coalesce(octet_length(part_boundaries),0) AS n
                   FROM event WHERE stream_id=?1 LIMIT ?2)",
            (sid,MAX_EVENTS+1),
            |r| Ok((
                r.get::<_,u64>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?,r.get::<_,u64>(3)?,
            )),
        )?)
    })?;
    if rows > MAX_EVENTS || largest > 2 * MIB || total > 256 * MIB || replay > 64 * MIB {
        return Err(Stop::Partial("budget"));
    }
    Ok(head)
}

fn verify(db: &Path, sid: &str, counts: &mut Counts) -> Check<()> {
    let store = snapshot(db)?;
    let head = head(&store, sid)?;
    // Map the physical cut to the replayed seal, not just the most recent id.
    let checkpoints = store.read_with(|db| {
        let mut stmt = db.prepare(
            "SELECT id,through_seq,through_gseq,epoch_no,context_spec_hash,context_hash FROM checkpoint
             WHERE session_id=?1 LIMIT ?2")?;
        let rows = stmt.query_map((sid, MAX_CHECKPOINTS+1), |r| {
            let id = r.get::<_, String>(0)?;
            let cut = (
                r.get::<_,u64>(1)?,
                r.get::<_,u64>(2)?,
                r.get::<_,u64>(3)?,
                r.get::<_,String>(4)?,
                r.get::<_,String>(5)?,
            );
            Ok((id, cut))
        })?;
        Ok(rows.collect::<Result<BTreeMap<_,_>,_>>()?)
    })?;
    if checkpoints.len() > MAX_CHECKPOINTS {
        return Err(Stop::Partial("budget"));
    }
    refs::verify(&store, sid, head.last_seq, counts)?;
    if checkpoints.is_empty() || head.active.is_none() {
        return Err(Stop::Partial("no_checkpoint"));
    }

    // Use the real restart reducer. Its normal missing-body fallback is useful
    // for live recovery, but must NOT certify an incomplete backup.
    let replay = reconstruct_session_context_from_events(&store, &SessionId::new(sid))
        .map_err(|_| Stop::Partial("replay_failed"))?;
    if store.offline_missing_blobs() != 0
        || replay.last_seq != head.last_seq
        || replay.active_checkpoint_id.as_ref().map(|id| id.as_str()) != head.active.as_deref()
        || replay.tower_state.epoch_no != head.epoch
        || replay.checkpoints.len() != checkpoints.len()
    {
        return Err(Stop::Partial("replay_mismatch"));
    }
    for cp in replay.checkpoints {
        let Some((seq, gseq, epoch, spec, hash)) = checkpoints.get(cp.checkpoint_id.as_str())
        else {
            return Err(Stop::Partial("replay_mismatch"));
        };
        if cp.through_seq != *seq
            || cp.through_gseq != *gseq
            || cp.epoch_no != *epoch
            || &cp.context_hash != hash
            || spec != hash
        {
            return Err(Stop::Partial("replay_mismatch"));
        }
        counts.checkpoints += 1;
    }
    Ok(())
}

pub(super) fn entry(args: &[String]) -> i32 {
    if matches!(args, [help] if help=="--help" || help=="-h")
        || matches!(args, [verify,help] if verify=="verify" && (help=="--help" || help=="-h"))
    {
        println!("{USAGE}");
        return 0;
    }
    let [verb, db_flag, db, sid_flag, sid] = args else {
        eprintln!("{USAGE}");
        return 2;
    };
    if verb != "verify"
        || db_flag != "--snapshot-db"
        || sid_flag != "--session-id"
        || db.is_empty()
        || sid.trim().is_empty()
        || sid.len() > 256
        || sid == "global"
    {
        eprintln!("{USAGE}");
        return 2;
    }
    let mut counts = Counts::default();
    let (status, reason, code) = match verify(Path::new(db), sid, &mut counts) {
        Ok(()) => ("verified", None, 0),
        Err(Stop::Partial(why)) => ("partial", Some(why), 1),
        Err(Stop::Unreadable) => ("unreadable", Some("snapshot_or_session_unavailable"), 1),
    };
    // Never serialize ids, paths, prompts, hashes, native handles or DB errors.
    println!(
        "{}",
        json!({"scope":"session_checkpoint","status":status,"reason":reason,"checked":counts})
    );
    code
}
