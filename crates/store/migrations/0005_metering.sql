-- Measurement confidence (source) is distinct from the caller's purpose.
ALTER TABLE usage ADD COLUMN purpose TEXT NOT NULL DEFAULT 'main' CHECK(purpose IN ('main','subagent','prefetch'));
ALTER TABLE usage ADD COLUMN provider_id TEXT;
ALTER TABLE usage ADD COLUMN model_id TEXT;
-- Total includes writes whose TTL is unknown; never assume those are 5m.
ALTER TABLE usage ADD COLUMN cache_write_total INTEGER;
CREATE INDEX usage_purpose ON usage(purpose, finalized_at_ms);
