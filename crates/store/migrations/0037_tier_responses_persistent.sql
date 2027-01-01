-- Persistent tier defaults are explicit Astra opt-ins. Provider kind is checked by the runtime.
-- Never use Persistent as a fallback target.
CREATE TABLE tier_binding_persistent_responses (
  scope TEXT NOT NULL CHECK(scope IN ('machine','project')),
  owner_id TEXT NOT NULL,
  tier TEXT NOT NULL CHECK(tier IN ('low','med','high','xhigh')),
  primary_provider_id TEXT NOT NULL,
  primary_model_id TEXT NOT NULL,
  default_thinking TEXT NOT NULL CHECK(default_thinking IN ('off','low','medium','high','xhigh','max','persistent')),
  fallback_provider_id TEXT,
  fallback_model_id TEXT,
  fallback_thinking TEXT CHECK(fallback_thinking IS NULL OR fallback_thinking IN ('off','low','medium','high','xhigh','max')),
  updated_at_ms INTEGER NOT NULL,
  CHECK(default_thinking <> 'persistent' OR primary_model_id = 'gpt-6.3-astra'),
  PRIMARY KEY(scope, owner_id, tier)
);
INSERT INTO tier_binding_persistent_responses SELECT * FROM tier_binding;
DROP TABLE tier_binding;
ALTER TABLE tier_binding_persistent_responses RENAME TO tier_binding;
