-- Persistent "always allow" approvals. directory / command_prefix are '' for an unrestricted rule.
-- At most one of the two is set on a scoped rule.
CREATE TABLE permission_always_rule (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  action TEXT NOT NULL,
  directory TEXT NOT NULL DEFAULT '',
  command_prefix TEXT NOT NULL DEFAULT '',
  created_at_ms INTEGER NOT NULL,
  UNIQUE (session_id, action, directory, command_prefix)
);
CREATE INDEX permission_always_rule_session ON permission_always_rule(session_id);
