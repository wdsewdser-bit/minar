-- SQLite cannot widen a column CHECK in place. Rebuild transactionally; preserve every row and key.
CREATE TABLE usage_cache_keeper (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES run(id), request_key TEXT NOT NULL,
 quota_bucket_id TEXT NOT NULL, source TEXT NOT NULL CHECK(source IN ('reported','estimated','unknown')),
 input_uncached INTEGER, cache_write_5m INTEGER, cache_write_1h INTEGER, cache_read INTEGER,
 output_total INTEGER, reasoning_output_subset INTEGER, tokens_saved_by_squash INTEGER DEFAULT 0,
 native_json TEXT NOT NULL CHECK(json_valid(native_json)), cost_policy_json TEXT NOT NULL CHECK(json_valid(cost_policy_json)),
 finalized_at_ms INTEGER NOT NULL,
 purpose TEXT NOT NULL DEFAULT 'main' CHECK(purpose IN ('main','subagent','prefetch','cache_keepalive')),
 provider_id TEXT, model_id TEXT, cache_write_total INTEGER, UNIQUE(run_id,request_key)
);
INSERT INTO usage_cache_keeper SELECT * FROM usage;
DROP TABLE usage;
ALTER TABLE usage_cache_keeper RENAME TO usage;
CREATE INDEX usage_purpose ON usage(purpose,finalized_at_ms);
