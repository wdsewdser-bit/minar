use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::StoreError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Migration {
    pub version: i64,
    pub sql: &'static str,
}

const THINKING_MAX: Migration = Migration {
    version: 11,
    sql: include_str!("../migrations/0011_thinking_max.sql"),
};

const THINKING_PERSISTENT: Migration = Migration {
    version: 32,
    sql: include_str!("../migrations/0032_thinking_persistent.sql"),
};

pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    sql: include_str!("../migrations/0001_init.sql"),
}, Migration {
    version: 2,
    sql: include_str!("../migrations/0002_canonical_user_messages.sql"),
}, Migration {
    version: 3,
    sql: include_str!("../migrations/0003_single_user_exec.sql"),
}, Migration {
    version: 4,
    sql: include_str!("../migrations/0004_claude_model_ids.sql"),
}, Migration {
    version: 5,
    sql: include_str!("../migrations/0005_metering.sql"),
}, Migration {
    version: 6,
    sql: include_str!("../migrations/0006_attachments.sql"),
}, Migration {version:7,sql:include_str!("../migrations/0007_cache_keepalive.sql")}, Migration {
    version: 8,
    sql: include_str!("../migrations/0008_job_notification.sql"),
}, Migration {
    version: 9,
    sql: include_str!("../migrations/0009_evidence_handles.sql"),
}, Migration {
    version: 10,
    sql: include_str!("../migrations/0010_file_change_membership.sql"),
}, THINKING_MAX, Migration {
    version: 12,
    sql: include_str!("../migrations/0012_run_quota_end.sql"),
}, Migration {
    version: 13,
    sql: include_str!("../migrations/0013_part_compaction.sql"),
}, Migration {
    version: 14,
    sql: include_str!("../migrations/0014_part_compaction_reference_indexes.sql"),
}, Migration {
    version: 15,
    sql: include_str!("../migrations/0015_quota_automation.sql"),
}, Migration {
    version: 16,
    sql: include_str!("../migrations/0016_event_query_indexes.sql"),
}, Migration {
    version: 17,
    sql: include_str!("../migrations/0017_event_activity_index.sql"),
}, Migration {
    version: 18,
    sql: include_str!("../migrations/0018_event_run_finished_index.sql"),
}, Migration {
    version: 19,
    sql: include_str!("../migrations/0019_input_body_refs.sql"),
}, Migration {
    version: 20,
    sql: include_str!("../migrations/0020_chapter_card_identity.sql"),
}, Migration {
    version: 21,
    sql: include_str!("../migrations/0021_team_cards.sql"),
}, Migration {
    version: 22,
    sql: include_str!("../migrations/0022_team_acceptance.sql"),
}, Migration {
    version: 23,
    sql: include_str!("../migrations/0023_team_kind.sql"),
}, Migration {
    version: 24,
    sql: include_str!("../migrations/0024_team_lead_acceptance.sql"),
}, Migration {
    version: 25,
    sql: include_str!("../migrations/0025_team_contract_paths.sql"),
}, Migration {
    version: 26,
    sql: include_str!("../migrations/0026_team_resident_owner.sql"),
}, Migration {
    version: 27,
    sql: include_str!("../migrations/0027_team_resident_acceptance.sql"),
}, Migration {
    version: 28,
    sql: include_str!("../migrations/0028_revoke_legacy_tool_devices.sql"),
}, Migration {
    version: 29,
    sql: include_str!("../migrations/0029_team_resident_quota_wait.sql"),
}, Migration {
    version: 30,
    sql: include_str!("../migrations/0030_team_root_quota_notice.sql"),
}, Migration {
    version: 31,
    sql: include_str!("../migrations/0031_responses_cache_write.sql"),
}, THINKING_PERSISTENT, Migration {
    version: 33,
    sql: include_str!("../migrations/0033_blob_references_and_message_parts.sql"),
}, Migration {
    version: 34,
    sql: include_str!("../migrations/0034_permission_always_rule.sql"),
}, Migration {
    version: 35,
    sql: include_str!("../migrations/0035_perf_indexes.sql"),
}];

/// 校验和先把 CRLF 归一为 LF，Windows 下 autocrlf 检出的副本与 LF 版本哈希一致；LF 输入的哈希不变，旧库兼容。
/// Normalizes CRLF to LF before hashing so autocrlf checkouts match the LF hash; LF input hashes unchanged (old DBs stay valid).
pub fn sql_checksum(sql: &str) -> String {
    let normalized = sql.replace("\r\n", "\n");
    blake3::hash(normalized.as_bytes()).to_hex().to_string()
}

/// Validate a running database without opening a writer or applying migrations.
pub fn check_hot_schema(db_path: &std::path::Path) -> Result<(), StoreError> {
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=1000;")?;
    let mut stmt =
        conn.prepare("SELECT version, checksum FROM schema_migration ORDER BY version")?;
    let records = stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut applied: std::collections::BTreeMap<_, _> = records.collect::<Result<_, _>>()?;
    for migration in MIGRATIONS {
        let expected = sql_checksum(migration.sql);
        let Some(actual) = applied.remove(&migration.version) else {
            return Err(StoreError::InvalidArgument(format!(
                "hot deploy requires migration {} to be already applied",
                migration.version
            )));
        };
        if actual != expected {
            return Err(StoreError::MigrationChecksumMismatch {
                version: migration.version,
                expected,
                actual,
            });
        }
    }
    if let Some((&version, _)) = applied.first_key_value() {
        return Err(StoreError::UnsupportedMigrationVersion { version });
    }
    Ok(())
}

pub fn apply_migrations(conn: &mut Connection) -> Result<(), StoreError> {
    apply_migrations_with(conn, MIGRATIONS)
}

pub fn apply_migrations_with(
    conn: &mut Connection,
    migrations: &[Migration],
) -> Result<(), StoreError> {
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;

    let mut sorted: Vec<Migration> = migrations.to_vec();
    sorted.sort_by_key(|m| m.version);

    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migration')",
            [],
            |row| row.get::<_, i64>(0),
        )?
        != 0;

    if has_table {
        let mut stmt = conn.prepare("SELECT version FROM schema_migration ORDER BY version ASC")?;
        let applied_versions = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        for v_res in applied_versions {
            let v = v_res?;
            if !sorted.iter().any(|m| m.version == v) {
                return Err(StoreError::UnsupportedMigrationVersion { version: v });
            }
        }
    }

    for m in sorted {
        let has_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migration')",
                [],
                |row| row.get::<_, i64>(0),
            )?
            != 0;

        let expected = sql_checksum(m.sql);
        if has_table {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT checksum FROM schema_migration WHERE version = ?1",
                    params![m.version],
                    |row| row.get(0),
                )
                .optional()?;

            if let Some(actual) = existing {
                if actual != expected {
                    return Err(StoreError::MigrationChecksumMismatch {
                        version: m.version,
                        expected,
                        actual,
                    });
                }
                continue;
            }
        }

        let rebuild = m == THINKING_MAX || m == THINKING_PERSISTENT;
        if rebuild {
            // SQLite only allows toggling foreign_keys outside a transaction.
            conn.pragma_update(None, "foreign_keys", false)?;
        }
        let legacy_alter: Option<i64> = if m == THINKING_PERSISTENT {
            // The replacement has the same columns and final name. Views such as
            // team_cards must keep referencing session while it is replaced.
            let previous = conn.pragma_query_value(None, "legacy_alter_table", |r| r.get(0))?;
            conn.pragma_update(None, "legacy_alter_table", true)?;
            Some(previous)
        } else { None };
        let applied = (|| -> Result<(), StoreError> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(m.sql)?;
            if rebuild {
                let mut stmt = tx.prepare("PRAGMA foreign_key_check")?;
                if stmt.exists([])? {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
                        Some("foreign key violation after thinking-level migration".into()),
                    ).into());
                }
            }
            tx.execute(
                "INSERT INTO schema_migration (version, checksum, applied_at_ms) VALUES (?1, ?2, ?3)",
                params![m.version, expected, now_unix_ms()],
            )?;
            tx.commit()?;
            Ok(())
        })();
        if let Some(previous) = legacy_alter {
            conn.pragma_update(None, "legacy_alter_table", previous)?;
        }
        if rebuild {
            conn.pragma_update(None, "foreign_keys", true)?;
        }
        applied?;
    }

    Ok(())
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod hot_schema_tests {
    use super::*;

    #[test]
    fn hot_schema_reads_current_wal_without_migrating_either_version() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("database.sqlite");
        let mut writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        apply_migrations(&mut writer).unwrap();
        // Keep a writer open while a separate read-only connection checks schema.
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        check_hot_schema(&path).unwrap();
        writer.execute_batch("ROLLBACK;").unwrap();

        let last = MIGRATIONS.last().unwrap().version;
        writer
            .execute("DELETE FROM schema_migration WHERE version=?1", [last])
            .unwrap();
        assert!(matches!(
            check_hot_schema(&path),
            Err(StoreError::InvalidArgument(_))
        ));
        assert_eq!(
            writer
                .query_row(
                    "SELECT count(*) FROM schema_migration WHERE version=?1",
                    [last],
                    |row| row.get::<_, u64>(0)
                )
                .unwrap(),
            0
        );

        writer.execute("INSERT INTO schema_migration(version, checksum, applied_at_ms) VALUES (?1, 'changed', 0)", [last]).unwrap();
        assert!(matches!(
            check_hot_schema(&path),
            Err(StoreError::MigrationChecksumMismatch { .. })
        ));
    }
}

#[test]
fn responses_cache_write_migration_preserves_old_lifetimes_and_unknowns() {
    let mut db = Connection::open_in_memory().unwrap();
    let legacy: Vec<_> = MIGRATIONS.iter().copied().filter(|m| m.version < 31).collect();
    apply_migrations_with(&mut db, &legacy).unwrap();
    // Use isolated metering fixtures without unrelated session/epoch foreign keys.
    db.pragma_update(None, "foreign_keys", false).unwrap();
    db.execute_batch(
        "INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,cache_write_5m,cache_write_1h,cache_write_total,native_json,cost_policy_json,finalized_at_ms)
        VALUES ('known','r','known','fixture','reported',10,20,30,'{}','{}',1),
               ('unknown','r','unknown','fixture','unknown',NULL,NULL,NULL,'{}','{}',1);"
    ).unwrap();
    // This fixture deliberately has no run foreign key. Scope it to the migration under test.
    let through_31: Vec<_> = MIGRATIONS.iter().copied().filter(|m| m.version <= 31).collect();
    apply_migrations_with(&mut db, &through_31).unwrap();
    for (id, expected) in [
        ("known", (Some(10),Some(20),Some(30),None,None)),
        ("unknown", (None,None,None,None,None)),
    ] {
        type Lifetimes = (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>);
        let actual: Lifetimes = db.query_row(
            "SELECT cache_write_5m,cache_write_1h,cache_write_total,cache_write_30m,cache_write_12h FROM usage WHERE id=?1",
            [id], |r| Ok((r.get::<_, Option<u64>>(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
        ).unwrap();
        assert_eq!(actual,expected);
    }
}
