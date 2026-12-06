-- Keep device IDs referenced by command_dedupe and other foreign keys.
-- Match the legacy synthetic token markers, not a user-selected label alone.
UPDATE device
SET revoked_at_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER),
    auth_revision = auth_revision + 1
WHERE client_kind = 'native' AND label = 'harness-tools' AND revoked_at_ms IS NULL
  AND (token_hash GLOB 'tools-tok-*'
    OR token_hash GLOB 'tools-pf-tok-*'
    OR token_hash GLOB 'tools-job-tok-*'
    OR token_hash GLOB 'tools-daemon-tok-*');
