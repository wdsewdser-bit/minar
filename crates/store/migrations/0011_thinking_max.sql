-- Rebuild only the three tables whose thinking CHECKs need to accept max.
-- The migration runner disables FK enforcement during the rebuild and checks it before committing.

CREATE TABLE tier_binding_thinking_max (
  scope TEXT NOT NULL CHECK(scope IN ('machine','project')),
  owner_id TEXT NOT NULL,
  tier TEXT NOT NULL CHECK(tier IN ('low','med','high','xhigh')),
  primary_provider_id TEXT NOT NULL,
  primary_model_id TEXT NOT NULL,
  default_thinking TEXT NOT NULL CHECK(default_thinking IN ('off','low','medium','high','xhigh','max')),
  fallback_provider_id TEXT,
  fallback_model_id TEXT,
  fallback_thinking TEXT CHECK(fallback_thinking IS NULL OR fallback_thinking IN ('off','low','medium','high','xhigh','max')),
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY(scope, owner_id, tier)
);
INSERT INTO tier_binding_thinking_max SELECT * FROM tier_binding;
DROP TABLE tier_binding;
ALTER TABLE tier_binding_thinking_max RENAME TO tier_binding;

CREATE TABLE session_thinking_max (
  id TEXT PRIMARY KEY REFERENCES stream(id),
  workspace_id TEXT NOT NULL REFERENCES workspace(id),
  parent_session_id TEXT REFERENCES session(id) ON DELETE RESTRICT,
  active_checkpoint_id TEXT REFERENCES checkpoint(id) ON DELETE RESTRICT,
  tx_start_checkpoint_id TEXT REFERENCES checkpoint(id) ON DELETE RESTRICT,
  title TEXT NOT NULL,
  baseline_tier TEXT NOT NULL DEFAULT 'med' CHECK(baseline_tier IN ('low','med','high','xhigh')),
  active_tier TEXT NOT NULL DEFAULT 'med' CHECK(active_tier IN ('low','med','high','xhigh')),
  backend_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  current_thinking TEXT NOT NULL DEFAULT 'medium' CHECK(current_thinking IN ('off','low','medium','high','xhigh','max')),
  override_duration TEXT NOT NULL DEFAULT 'pinned' CHECK(override_duration IN ('once','turn','pinned')),
  consecutive_low_failures INTEGER NOT NULL DEFAULT 0,
  epoch_no INTEGER NOT NULL DEFAULT 1,
  features_json TEXT NOT NULL CHECK(json_valid(features_json)),
  policy_json TEXT NOT NULL CHECK(json_valid(policy_json)),
  settings_json TEXT NOT NULL CHECK(json_valid(settings_json)),
  state TEXT NOT NULL CHECK(state IN ('idle','running','paused','archived','deleted')),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
INSERT INTO session_thinking_max SELECT * FROM session;
DROP TABLE session;
ALTER TABLE session_thinking_max RENAME TO session;
CREATE INDEX session_workspace_updated ON session(workspace_id,updated_at_ms DESC,id);

CREATE TABLE run_thinking_max (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  epoch_no INTEGER NOT NULL,
  tier TEXT NOT NULL CHECK(tier IN ('low','med','high','xhigh')),
  backend_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  thinking_level TEXT NOT NULL CHECK(thinking_level IN ('off','low','medium','high','xhigh','max')),
  state TEXT NOT NULL CHECK(state IN ('starting','running','gated','stopping','succeeded','failed','cancelled','uncertain')),
  budget_json TEXT NOT NULL CHECK(json_valid(budget_json)),
  authorization_json TEXT NOT NULL CHECK(json_valid(authorization_json)),
  started_at_ms INTEGER NOT NULL,
  ended_at_ms INTEGER
);
INSERT INTO run_thinking_max SELECT * FROM run;
DROP TABLE run;
ALTER TABLE run_thinking_max RENAME TO run;
CREATE UNIQUE INDEX run_one_active_per_session ON run(session_id)
  WHERE state IN ('starting','running','gated','stopping');
