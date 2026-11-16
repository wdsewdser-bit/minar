-- Personal single-user devices retain identity/cookies; revoked devices remain untouched.
UPDATE device SET scopes_json=json_insert(scopes_json,'$[#]','exec')
WHERE revoked_at_ms IS NULL AND NOT EXISTS (SELECT 1 FROM json_each(device.scopes_json) WHERE value='exec');
