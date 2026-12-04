//! Local AGY SQLite/protobuf fork. Never open the original database for writing.
use harness_types::ProviderError;
use rusqlite::{types::Value, Connection};
use std::{
    fs,
    path::{Path, PathBuf},
};
fn error(e: impl ToString) -> ProviderError {
    ProviderError::Protocol {
        message: format!("AGY fork: {}", e.to_string()),
    }
}
fn uuid() -> Result<String, ProviderError> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(error)?;
    b[6] = (b[6] & 15) | 64;
    b[8] = (b[8] & 63) | 128;
    let h = b.iter().map(|b| format!("{b:02x}")).collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}
fn digest(p: &Path) -> Result<Option<blake3::Hash>, ProviderError> {
    match fs::read(p) {
        Ok(b) => Ok(Some(blake3::hash(&b))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(error(e)),
    }
}
fn tree_files(root: &Path) -> Result<Vec<PathBuf>, ProviderError> {
    let mut out = vec![];
    if root.exists() {
        for e in fs::read_dir(root).map_err(error)? {
            let e = e.map_err(error)?;
            let ty = e.file_type().map_err(error)?;
            if ty.is_symlink() {
                return Err(error("refusing symlink in conversation history"));
            }
            if ty.is_dir() {
                out.extend(tree_files(&e.path())?);
            } else if ty.is_file() {
                out.push(e.path());
            }
        }
    }
    out.sort();
    Ok(out)
}
pub struct Fork {
    pub id: String,
    source: Vec<(PathBuf, Option<blake3::Hash>)>,
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    original_brain: Option<(PathBuf, Vec<PathBuf>)>,
}
impl Fork {
    pub fn create(root: &Path, id: &str) -> Result<Self, ProviderError> {
        if id.len() != 36 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
            return Err(error("invalid conversation id"));
        }
        let new = uuid()?;
        let src = root.join(format!("{id}.db"));
        let dst = root.join(format!("{new}.db"));
        let mut fork = Self {
            id: new.clone(),
            source: vec![],
            files: vec![],
            dirs: vec![],
            original_brain: None,
        };
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{suffix}", src.display()));
            fork.source.push((p.clone(), digest(&p)?));
        }
        if fork.source[0].1.is_none() {
            return Err(error("conversation baseline database is missing"));
        }
        // Snapshot first; opening only the copy avoids touching the original WAL/SHM.
        for suffix in ["", "-wal"] {
            let p = PathBuf::from(format!("{}{suffix}", src.display()));
            let q = PathBuf::from(format!("{}{suffix}", dst.display()));
            if p.exists() {
                fork.files.push(q.clone());
                fs::copy(&p, &q).map_err(error)?;
            }
        }
        fork.files.extend([
            PathBuf::from(format!("{}-shm", dst.display())),
            PathBuf::from(format!("{}-journal", dst.display())),
        ]);
        if let Some(base) = root.parent() {
            fork.dirs.push(base.join("brain").join(&new));
            let brain = base.join("brain").join(id);
            let files = tree_files(&brain)?;
            for p in &files {
                fork.source.push((p.clone(), digest(p)?));
            }
            fork.original_brain = Some((brain, files));
        }
        fork.verify()?;
        let mut db = Connection::open_with_flags(&dst, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(error)?;
        let tx = db.transaction().map_err(error)?;
        let old_trajectory: String = tx
            .query_row(
                "SELECT trajectory_id FROM trajectory_meta WHERE cascade_id=?1",
                [id],
                |r| r.get(0),
            )
            .map_err(error)?;
        if old_trajectory.len() != 36 {
            return Err(error("unsupported trajectory identity length"));
        }
        let new_trajectory = uuid()?;
        let replacements = [
            (id.as_bytes(), new.as_bytes()),
            (old_trajectory.as_bytes(), new_trajectory.as_bytes()),
        ];
        let tables = {
            let mut q=tx.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'").map_err(error)?;
            let rows = q.query_map([], |r| r.get::<_, String>(0)).map_err(error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(error)?
        };
        for table in tables {
            if !table
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(error("unsupported schema"));
            }
            let columns = {
                let mut q = tx
                    .prepare(&format!("PRAGMA table_info({table})"))
                    .map_err(error)?;
                let rows = q.query_map([], |r| r.get::<_, String>(1)).map_err(error)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(error)?
            };
            let rows = {
                let mut q = tx
                    .prepare(&format!("SELECT rowid,* FROM {table}"))
                    .map_err(error)?;
                let n = columns.len();
                let rows = q
                    .query_map([], |r| {
                        let id = r.get::<_, i64>(0)?;
                        let values = (1..=n)
                            .map(|i| r.get::<_, Value>(i))
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok((id, values))
                    })
                    .map_err(error)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(error)?
            };
            for (rowid, values) in rows {
                for (col, value) in columns.iter().zip(values) {
                    let mut bytes = match &value {
                        Value::Blob(b) => b.clone(),
                        Value::Text(t) => t.as_bytes().to_vec(),
                        _ => continue,
                    };
                    let mut changed = false;
                    for (from, to) in replacements {
                        let mut at = 0;
                        while at + from.len() <= bytes.len() {
                            if &bytes[at..at + from.len()] == from {
                                bytes[at..at + from.len()].copy_from_slice(to);
                                changed = true;
                                at += from.len();
                            } else {
                                at += 1;
                            }
                        }
                    }
                    if changed {
                        let v = match value {
                            Value::Text(_) => Value::Text(String::from_utf8(bytes).map_err(error)?),
                            _ => Value::Blob(bytes),
                        };
                        tx.execute(
                            &format!("UPDATE {table} SET \"{col}\"=?1 WHERE rowid=?2"),
                            rusqlite::params![v, rowid],
                        )
                        .map_err(error)?;
                    }
                }
            }
        }
        tx.commit().map_err(error)?;
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .map_err(error)?;
        drop(db);
        fork.verify()?;
        Ok(fork)
    }
    pub fn verify(&self) -> Result<(), ProviderError> {
        if let Some((root, files)) = &self.original_brain {
            if tree_files(root)? != *files {
                return Err(error("original history file list changed"));
            }
        }
        for (p, hash) in &self.source {
            if digest(p)? != *hash {
                return Err(error(format!("original changed: {}", p.display())));
            }
        }
        Ok(())
    }
    pub fn cleanup(&self) -> Result<(), ProviderError> {
        for d in &self.dirs {
            if d.exists() {
                fs::remove_dir_all(d).map_err(error)?;
            }
        }
        for p in &self.files {
            if p.exists() {
                fs::remove_file(p).map_err(error)?;
            }
        }
        Ok(())
    }
}
impl Drop for Fork {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_baseline_leaves_no_fork_database() {
        let root = std::env::temp_dir().join(format!("harness-agy-fork-{}", uuid().unwrap()));
        fs::create_dir_all(&root).unwrap();
        assert!(Fork::create(&root, &uuid().unwrap()).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn fork_changes_only_copy() {
        let root = std::env::temp_dir().join(format!("harness-agy-fork-{}", uuid().unwrap()));
        fs::create_dir_all(&root).unwrap();
        let id = uuid().unwrap();
        let p = root.join(format!("{id}.db"));
        let db = Connection::open(&p).unwrap();
        db.execute_batch("CREATE TABLE trajectory_meta(trajectory_id TEXT,cascade_id TEXT);CREATE TABLE steps(idx INTEGER PRIMARY KEY, data BLOB)").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES (?1,?2)",
            [uuid().unwrap(), id.clone()],
        )
        .unwrap();
        db.execute("INSERT INTO steps VALUES (1,?1)", [id.as_bytes()])
            .unwrap();
        drop(db);
        let f = Fork::create(&root, &id).unwrap();
        f.verify().unwrap();
        let c = Connection::open(root.join(format!("{}.db", f.id))).unwrap();
        assert_eq!(
            c.query_row("SELECT cascade_id FROM trajectory_meta", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            f.id
        );
        drop(c);
        drop(f);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
