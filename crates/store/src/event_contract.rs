//! One write-side envelope check for both typed appends and direct SQL. The
//! connection-local trigger is not a migration and never replays/edits history.
use harness_types::PERSISTENT_EVENT_TYPES;
use rusqlite::Connection;

// The frozen SPEC 1.4 list has 37 kinds. Four additional struct variants
// appear in PersistentEvent, and live parts/session directory use raw objects.
// Other extensions and new event versions retain their own payload contracts.
const EXTRA_OBJECTS: &[&str] = &[
    "context.handoff_advised",
    "input.dispatching",
    "input.uncertain",
    "provider.warning",
    "message.part",
    "session.listed",
    "session.deleted",
];

pub(crate) fn install(conn: &Connection) -> rusqlite::Result<()> {
    // Only compile-time type names enter this DDL, never an event or user value.
    let objects = PERSISTENT_EVENT_TYPES
        .iter()
        .chain(EXTRA_OBJECTS)
        .map(|s| format!("'{}'", s.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    conn.execute_batch(&format!(
        "CREATE TEMP TRIGGER minar_event_envelope BEFORE INSERT ON main.event
        WHEN trim(NEW.event_id)='' OR trim(NEW.type)=''
         OR (NEW.event_version=1 AND substr(NEW.payload_json,1,1)<>'{{'
             AND json_type(NEW.payload_json)<>'object' AND NEW.type IN ({objects}))
        BEGIN SELECT RAISE(ABORT, 'invalid persistent event envelope'); END;"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_checks_raw_and_bound_appends_without_changing_historical_or_extension_rows() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE event(event_id TEXT,type TEXT,event_version INTEGER,payload_json TEXT);
            INSERT INTO event VALUES ('legacy','message.part',1,'null');",
        )
        .unwrap();
        let schema = || {
            db.query_row("PRAGMA main.schema_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = schema();
        install(&db).unwrap();
        assert_eq!(schema(), before);
        assert_eq!(
            db.query_row(
                "SELECT payload_json FROM event WHERE event_id='legacy'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "null"
        );
        for kind in PERSISTENT_EVENT_TYPES.iter().chain(EXTRA_OBJECTS) {
            let append =
                |body: &str| db.execute("INSERT INTO event VALUES ('id',?1,1,?2)", (kind, body));
            assert_eq!(append(" \n{}").unwrap(), 1);
            assert!(append("[]").is_err(), "{kind}");
        }
        for sql in [
            "INSERT INTO event VALUES ('','provider.warning',1,'{}')",
            "INSERT INTO event VALUES ('id',' ',1,'{}')",
            "INSERT INTO event VALUES ('id','message.part',1,'null')",
        ] {
            assert!(db.execute_batch(sql).is_err());
        }
        db.execute_batch(
            "INSERT INTO event VALUES ('id','future.extension',1,'[]');
            INSERT INTO event VALUES ('id','run.started',2,'[]');",
        )
        .unwrap();
    }
}
