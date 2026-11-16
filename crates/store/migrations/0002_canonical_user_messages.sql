-- Preserve old references to immutable context blobs.
CREATE TABLE message_alias (duplicate_id TEXT PRIMARY KEY, canonical_id TEXT NOT NULL, session_id TEXT NOT NULL, CHECK(duplicate_id <> canonical_id));
