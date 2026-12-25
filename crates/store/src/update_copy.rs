//! A copy of the database from before a newer release changes it. An older release does not open a database with
//! migrations that it does not know, so this copy is the way back.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension};

use crate::{migrate::MIGRATIONS, StoreError};

/// A complete copy of the database under a temporary name. Give it its real name, or drop it to remove it.
pub(crate) struct StagedCopy(PathBuf);

impl StagedCopy {
    /// Copies the database of `conn` to a new file beside `target` that only the user can open.
    pub(crate) fn create(conn: &Connection, target: &Path) -> Result<Self, StoreError> {
        let nonce: String = conn.query_row("SELECT hex(randomblob(16))", [], |row| row.get(0))?;
        let path = target.with_extension(format!("{nonce}.sqlite.partial"));
        drop(fs::File::create_new(&path)?);
        let copy = Self(path);
        harness_process::restrict_to_user(&copy.0, harness_process::Access::Full)?;
        let path = copy.0.to_str().ok_or_else(|| StoreError::InvalidArgument("non-UTF8 path of a copy".into()))?;
        conn.execute("VACUUM INTO ?1", [path])?;
        fs::OpenOptions::new().write(true).open(&copy.0)?.sync_all()?;
        Ok(copy)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

const PREFIX: &str = "before-update-of-schema-";

/// Copies a database that lacks some of our migrations to `<root>/backups`, and removes the copy of an earlier update.
/// Returns the new copy.
pub(crate) fn copy_before_update(conn: &Connection, root: &Path) -> Result<Option<PathBuf>, StoreError> {
    let Some(schema) = outdated_schema(conn)? else { return Ok(None) };
    let folder = root.join("backups");
    fs::create_dir_all(&folder)?;
    let name = format!("{PREFIX}{schema}.sqlite");
    let target = folder.join(&name);
    eprintln!("Copying the database to {} before the update.", target.display());
    fs::rename(StagedCopy::create(conn, &target)?.path(), &target)?;
    remove_older_copies(&folder, &name)?;
    Ok(Some(target))
}

/// The newest migration of a database that has rows of an older release. `None` for a new and for a current one, and for
/// one of a newer release, which will be refused.
fn outdated_schema(conn: &Connection) -> Result<Option<i64>, StoreError> {
    let new = conn
        .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migration'", [], |_| Ok(()))
        .optional()?
        .is_none();
    if new {
        return Ok(None);
    }
    let (applied, newest): (usize, Option<i64>) =
        conn.query_row("SELECT count(*), max(version) FROM schema_migration", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let known = MIGRATIONS.iter().map(|migration| migration.version).max();
    Ok(newest.filter(|_| applied < MIGRATIONS.len() && newest <= known))
}

fn remove_older_copies(folder: &Path, newest: &str) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(|name| name.starts_with(PREFIX) && name != newest) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apply_migrations, migrate::apply_migrations_with, Store, StoreConfig};

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn an_update_keeps_one_copy_that_the_previous_release_can_open() {
        let root = tempfile::tempdir().unwrap();
        let previous = &MIGRATIONS[..MIGRATIONS.len() - 1];
        let schema = previous.last().unwrap().version;
        let mut db = Connection::open(root.path().join("database.sqlite")).unwrap();
        apply_migrations_with(&mut db, previous).unwrap();
        db.execute("INSERT INTO meta(key, value_json) VALUES ('of the user', '1')", []).unwrap();
        drop(db);
        let backups = root.path().join("backups");
        fs::create_dir(&backups).unwrap();
        for other in ["before-update-of-schema-3.sqlite", "before-update-of-schema-4.AB.sqlite.partial", "own.sqlite"] {
            fs::write(backups.join(other), "").unwrap();
        }

        drop(Store::open(StoreConfig::new(root.path())).unwrap());
        let copy = format!("before-update-of-schema-{schema}.sqlite");
        assert_eq!(names(&backups), [copy.as_str(), "own.sqlite"]);
        let mut old = Connection::open(backups.join(&copy)).unwrap();
        apply_migrations_with(&mut old, previous).expect("the previous release opens it");
        assert!(old.query_row("SELECT 1 FROM meta WHERE key='of the user'", [], |_| Ok(())).is_ok());
        drop(old);

        fs::remove_file(backups.join(&copy)).unwrap();
        drop(Store::open(StoreConfig::new(root.path())).unwrap());
        assert_eq!(names(&backups), ["own.sqlite"], "a current database needs no copy");
    }

    #[test]
    fn a_new_database_and_one_of_a_newer_release_are_not_copied() {
        let root = tempfile::tempdir().unwrap();
        let mut db = Connection::open_in_memory().unwrap();
        assert_eq!(copy_before_update(&db, root.path()).unwrap(), None);
        apply_migrations(&mut db).unwrap();
        assert_eq!(copy_before_update(&db, root.path()).unwrap(), None);
        db.execute_batch(
            "DELETE FROM schema_migration WHERE version=1;
             INSERT INTO schema_migration(version, checksum, applied_at_ms) VALUES (100000, '', 0);",
        )
        .unwrap();
        assert_eq!(copy_before_update(&db, root.path()).unwrap(), None);
        assert!(names(root.path()).is_empty());
    }
}
