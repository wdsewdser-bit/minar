-- Keep billed OpenAI write lifetimes separate from Anthropic 5m/1h.
-- Legacy/unknown usage has NULLs, not zero cache writes.
ALTER TABLE usage ADD COLUMN cache_write_30m INTEGER CHECK(cache_write_30m >= 0);
ALTER TABLE usage ADD COLUMN cache_write_12h INTEGER CHECK(cache_write_12h >= 0);
