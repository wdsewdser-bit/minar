// What flight-recorder.mjs says about a small database: two sessions, three requests, eleven events.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createDatabase } from "./test/database.mjs";
import { tempFolder } from "./test/resources.mjs";

const script = fileURLToPath(new URL("./flight-recorder.mjs", import.meta.url));
const folder = tempFolder("flight-recorder-test-");
const file = join(folder, "database.sqlite");
const claude = ["claude-bridge", "claude-haiku-5-5"];
const agy = ["agy", "gemini-4-hydrogen"];

function fill(db) {
  const insert = (table, row) => {
    const names = Object.keys(row);
    db.prepare(`INSERT INTO ${table} (${names}) VALUES (${names.map(() => "?")})`).run(...Object.values(row));
  };
  insert("workspace", { id: "ws", path_display: "D:/tmp/ws", path_key: "d:/tmp/ws", created_at_ms: 1000 });
  for (const id of ["ses_1", "ses_2"]) {
    insert("stream", { id, kind: "session", last_seq: 10 });
    insert("session", {
      ...{ id, workspace_id: "ws", title: id, backend_id: claude[0], model_id: claude[1], state: "idle" },
      ...{ features_json: "{}", policy_json: "{}", settings_json: "{}", created_at_ms: 1000, updated_at_ms: 2000 },
    });
  }
  for (const [id, session_id, tier, [backend_id, model_id], thinking_level, state, started_at_ms, ended_at_ms] of [
    ["run_1a", "ses_1", "med", claude, "low", "succeeded", 1000, 1500],
    ["run_1b", "ses_1", "high", agy, "high", "failed", 2000, 2500],
    ["run_2a", "ses_2", "low", claude, "off", "succeeded", 3000, 3500],
  ]) {
    const row = { id, session_id, tier, backend_id, model_id, thinking_level, state, started_at_ms, ended_at_ms };
    insert("run", { ...row, epoch_no: 1, budget_json: "{}", authorization_json: "{}" });
  }
  for (const [run_id, purpose, [provider_id, model_id], source, tokens, native, finalized_at_ms] of [
    ["run_1a", "main", claude, "reported", [100, 0, 100, 800, 50, 10, 0], { prefix_hash: "px_abc" }, 1500],
    ["run_1b", "prefetch", agy, "estimated", [200, 100, 0, 200, 80, 20, 30], {}, 2500],
    ["run_2a", "cache_keepalive", claude, "reported", [50, 0, 0, 450, 10, 0, 0], {}, 3500],
  ]) {
    const [input_uncached, cache_write_5m, cache_write_1h, cache_read, output_total] = tokens;
    insert("usage", {
      ...{ id: run_id, run_id, request_key: run_id, quota_bucket_id: "bucket", source, purpose, provider_id, model_id },
      ...{ input_uncached, cache_write_5m, cache_write_1h, cache_write_total: cache_write_5m + cache_write_1h },
      ...{ cache_read, output_total, reasoning_output_subset: tokens[5], tokens_saved_by_squash: tokens[6] },
      ...{ native_json: JSON.stringify(native), cost_policy_json: "{}", finalized_at_ms },
    });
  }
  let seq = 0;
  for (const [stream_id, run_id, at_ms, type, payload] of [
    ["ses_1", "run_1a", 1100, "effort.changed", { active_tier: "med" }],
    ["ses_1", "run_1a", 1200, "context.activated", { reason: "rewind_squash" }],
    ["ses_1", "run_1a", 1300, "provider.warning", { code: "AGY_HANDOFF_REBUILD" }],
    ["ses_1", "run_1a", 1350, "decision.completed", { fallback: true }],
    ["ses_1", "run_1a", 1400, "tool.state", { state: "completed", display: { body: "hello world" } }],
    ["ses_1", "run_1a", 1450, "message.part", { kind: "text", text: "hi" }],
    ["ses_1", "run_1a", 1500, "run.finished", { status: "succeeded" }],
    ["ses_1", "run_1b", 2500, "run.finished", { status: "failed" }],
    ["ses_2", null, 3100, "cache.keepalive", { hit: true }],
    ["ses_2", "run_2a", 3200, "tool.state", { state: "failed", error: "boom", display: { body: "err" } }],
    ["ses_2", "run_2a", 3500, "run.finished", { status: "succeeded" }],
  ]) {
    const row = { event_id: `e${++seq}`, stream_id, seq, type, event_version: 1, at_ms, run_id };
    insert("event", { ...row, payload_json: JSON.stringify(payload) });
  }
}

const run = (...args) => execFileSync(process.execPath, [script, "--db", file, ...args], { encoding: "utf8" });

test("the report counts requests, tokens and events, for all sessions, for one, and from a point in time", () => {
  const db = createDatabase(file);
  fill(db);
  db.close();

  const all = JSON.parse(run("--json"));
  assert.equal(all.meta.total_events, 11);
  assert.deepEqual(all.overall.usage, {
    request_count: 3,
    input_uncached: 350,
    cache_read: 1450,
    cache_write_5m: 100,
    cache_write_1h: 100,
    cache_write_total: 200,
    output_total: 140,
    reasoning_output_subset: 30,
    tokens_saved_by_squash: 30,
    cache_hit_rate: 1450 / (350 + 1450 + 200),
  });
  assert.deepEqual(all.overall.events, {
    window_switch_count: 1,
    rewind_count: 1,
    keepalive_count: 1,
    model_or_tier_switch_count: 1,
    retry_count: 1,
    error_count: 2, // the call that failed and the run that failed
    run_succeeded_count: 2,
    run_failed_count: 1,
    run_cancelled_count: 0,
    tool_result_chars: "hello world".length + "err".length,
    tool_result_events_with_body: 2,
  });
  assert.deepEqual(all.unclassified_events, [{ type: "message.part", count: 1 }]);
  assert.equal(all.requests[0].prefix_hash, "px_abc");

  const { sessions, overall } = JSON.parse(run("--json", "--session", "ses_1"));
  assert.deepEqual(
    sessions.map((session) => session.session_id),
    ["ses_1"],
  );
  assert.equal(overall.usage.cache_hit_rate, 1000 / (300 + 1000 + 200));
  assert.equal(sessions[0].by_purpose.main.request_count, 1);
  assert.equal(sessions[0].by_purpose.prefetch.request_count, 1);
  assert.equal(sessions[0].by_model[claude[1]].cache_read, 800);
  assert.equal(sessions[0].events.tool_result_chars, "hello world".length);

  const late = JSON.parse(run("--json", "--since-ms", "3000")).overall;
  assert.deepEqual([late.usage.request_count, late.usage.cache_read, late.events.run_succeeded_count], [1, 450, 1]);

  const markdown = join(folder, "report.md");
  assert.equal(run("--out", markdown), "");
  const text = readFileSync(markdown, "utf8");
  for (const part of ["72.50%", "`ses_2`", "px_abc", "| message.part | 1 |"]) assert.ok(text.includes(part), part);
});
