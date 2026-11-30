//! Generate a new SQLite copy and compact only that copy.
use harness_store::{
    apply_migrations,
    part_compaction::{compact_run, historical_runs},
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::{
    error::Error,
    fs::OpenOptions,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn run(source: &Path, output: &Path) -> Result<(usize, usize)> {
    if !source.is_file() {
        return Err("source must be an existing SQLite file".into());
    }
    let output_str = output.to_str().ok_or("output path must be UTF-8")?;
    let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // VACUUM INTO also accepts an existing empty file. Reserve the name
    // exclusively first, so neither an empty file nor a symlink is overwritten.
    let reservation = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    source.execute("VACUUM INTO ?1", [output_str])?;
    drop(source);
    drop(reservation);
    let mut c = Connection::open_with_flags(output, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    apply_migrations(&mut c)?;
    let runs = historical_runs(&c)?;
    let mut deleted = 0;
    for (sid, run) in &runs {
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        deleted += compact_run(&tx, sid, run)?;
        tx.commit()?;
    }
    Ok((runs.len(), deleted))
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(s), Some(source), Some(o), Some(output), None) = (
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) else {
        return Err(
            "usage: compact_history_copy --source SOURCE.sqlite --output NEW_COPY.sqlite".into(),
        );
    };
    if s != "--source" || o != "--output" {
        return Err("expected --source and --output".into());
    }
    let (runs, deleted) = run(&PathBuf::from(source), &PathBuf::from(output))?;
    println!("checked {runs} terminal runs; removed {deleted} redundant rows in the copy");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::{apply_migrations_with, queries, MIGRATIONS};

    #[test]
    fn legacy_source_is_byte_identical_and_existing_output_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.sqlite");
        let output = dir.path().join("copy.sqlite");
        let empty = dir.path().join("empty.sqlite");
        std::fs::File::create(&empty).unwrap();
        {
            let mut c = Connection::open(&source).unwrap();
            apply_migrations_with(&mut c, &MIGRATIONS[..12]).unwrap();
            c.execute_batch(r#"INSERT INTO stream(id,kind,last_seq) VALUES('s','session',4);
                   INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES
                   ('a','s',1,'run.started',1,1,'r','{}'),('b','s',2,'message.part',1,2,'r','{"text":"中文"}'),
                   ('c','s',3,'message.part',1,3,'r','{"text":"🙂"}'),('d','s',4,'run.finished',1,4,'r','{}');"#).unwrap();
        }
        let bytes = std::fs::read(&source).unwrap();
        assert!(run(&source, &source).is_err());
        assert!(run(&source, &empty).is_err());
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
        assert_eq!(run(&source, &output).unwrap(), (1, 1));
        let output_bytes = std::fs::read(&output).unwrap();
        assert!(run(&source, &output).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), output_bytes);
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        let c = Connection::open(&output).unwrap();
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM event WHERE type='message.part'",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            queries::list_events(&c, "s", 1, 2)
                .unwrap()
                .iter()
                .map(|e| e.payload_json["text"].as_str().unwrap())
                .collect::<String>(),
            "中文🙂"
        );
        assert_eq!(
            c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }
}
