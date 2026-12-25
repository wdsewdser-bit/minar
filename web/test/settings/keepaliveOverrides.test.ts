import assert from "node:assert/strict";
import { test } from "node:test";
import {
  editOverride,
  type KeepaliveField,
  overrideOf,
  overridePlaceholder,
} from "../../src/features/settings/keepaliveOverrides.ts";
import { mergeKeepalive } from "../../src/features/usage/cacheKeepalive.ts";
import type { CacheKeepaliveConfig } from "../../src/rpc/wire.ts";

const config: CacheKeepaliveConfig = {
  enabled: true,
  max_idle_keepalives: 3,
  subagent_max_idle_keepalives: 1,
  min_prefix_tokens: 1024,
  max_consecutive_failures: 2,
  max_rate_limit_percent: 90,
  keepalive_interval_secs: 240,
  providers: {},
  models: {},
  provider_max_idle_keepalives: {},
  model_max_idle_keepalives: {},
};

const provider = { provider: "claude", defaultTtl: 3600 };

const model = { ...provider, model: "opus" };

const FIELDS: KeepaliveField[] = ["ttl", "interval", "count"];

const edit = (from: CacheKeepaliveConfig, ...change: [KeepaliveField, typeof provider | typeof model, string]) => {
  const result = editOverride(from, ...change);
  assert.ok(result.ok, result.ok ? "" : result.error);
  return result.config;
};

test("a value counts for its provider or its model only, and an empty text takes it back", () => {
  let next = config;
  for (const [field, text, value] of [
    ["ttl", "10m", 600],
    ["interval", "5m", 300],
    ["count", "7", 7],
  ] as const) {
    next = edit(next, field, provider, text);
    assert.equal(overrideOf(next, field, provider), value);
    assert.equal(overrideOf(next, field, model), undefined);
    const both = edit(next, field, model, field === "interval" ? "4m" : text);
    assert.equal(overrideOf(both, field, model), field === "interval" ? 240 : value);
    assert.deepEqual(edit(edit(both, field, model, ""), field, model, ""), {
      ...next,
      [{ ttl: "models", interval: "model_keepalive_intervals", count: "model_max_idle_keepalives" }[field]]: {},
    });
  }
  assert.deepEqual(config.providers, {}, "the settings that were read stay as they are");
});

test("the same value again leaves the settings alone", () => {
  const set = edit(config, "ttl", provider, "1h");
  assert.equal(edit(set, "ttl", provider, "3600"), set);
  for (const field of FIELDS) assert.equal(edit(config, field, model, "  "), config);
});

test("a text that is no value or an interval beyond the cache lifetime is explained", () => {
  const error = (...change: Parameters<typeof editOverride>) => {
    const result = editOverride(...change);
    return result.ok ? "" : result.error;
  };
  assert.match(
    error(config, "ttl", provider, "soon"),
    /Enter seconds, or a number with m or h \(such as 300, 5m or 1h\)/,
  );
  assert.match(error(config, "ttl", provider, "20"), /It must be 0 \(off\) or 31 to 604800 seconds/);
  assert.match(error(config, "count", model, "-1"), /whole number from 0 to 10000/);
  assert.match(error(config, "interval", model, "1h"), /The interval must be shorter than the cache lifetime \(1h\)/);
  const short = edit(config, "ttl", provider, "5m");
  assert.match(error(short, "interval", model, "5m"), /The interval must be shorter than the cache lifetime \(5m\)/);
  assert.equal(error(edit(short, "ttl", model, "1h"), "interval", model, "5m"), "", "the model has its own lifetime");
});

test("an empty field shows what it stands for", () => {
  const shown = (from: CacheKeepaliveConfig, target: typeof provider | typeof model) =>
    FIELDS.map((field) => overridePlaceholder(from, field, target));
  assert.deepEqual(shown(config, provider), ["cache 1h", "default 4m", "up to 3"]);
  assert.deepEqual(shown(config, model), ["default 1h", "default 4m", "default 3"]);
  let next = edit(config, "count", provider, "9");
  next = edit(next, "interval", provider, "10m");
  assert.deepEqual(shown(next, model), ["default 1h", "default 10m", "default 9"]);
  next = edit(next, "ttl", provider, "5m");
  assert.deepEqual(shown(next, model), ["default 5m", "auto 245s", "default 9"], "10 minutes do not fit into 5");
});

test("newer limits of a model stay unless they were edited", () => {
  const before: CacheKeepaliveConfig = { ...config, providers: { p: 300 }, models: {} };
  const latest = { ...before, providers: { p: 600 }, models: { p: { m: 300 } } };
  const edited = { ...before, enabled: false };
  assert.deepEqual(mergeKeepalive(latest, before, edited), { ...latest, enabled: false });
  assert.deepEqual(mergeKeepalive(latest, before, edited, "{}").providers, {});
});

test("editing one limit keeps newer values and deletions of the others", () => {
  const before: CacheKeepaliveConfig = { ...config, providers: { p: 300 }, models: { p: { a: 300, b: 600 } } };
  const latest = { ...before, providers: { p: 900 }, models: { p: { a: 300, c: 200 } } };
  const draft = JSON.stringify({ providers: before.providers, models: { p: { a: 120, b: 600 } } });
  const result = mergeKeepalive(latest, before, before, draft);
  assert.deepEqual(result.providers, latest.providers);
  assert.deepEqual(result.models, { p: { a: 120, c: 200 } });
});
