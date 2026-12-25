// flight-recorder.mjs over a small database with two sessions.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import { before, test } from "node:test";
import { fileURLToPath } from "node:url";
import { createHarnessDb } from "./harness-db.mjs";
import { tempDir } from "./temp-dir.mjs";

const script = fileURLToPath(new URL("../flight-recorder.mjs", import.meta.url));
const directory = tempDir("flight recorder");
const dbPath = path.join(directory, "test.sqlite");

function insert(db, table, row) {
  const names = Object.keys(row);
  db.prepare(`INSERT INTO ${table} (${names}) VALUES (${names.map(() => "?")})`).run(...Object.values(row));
}

before(() => {
  const db = createHarnessDb(dbPath);
  insert(db, "workspace", { id: "ws_1", path_display: "D:/tmp/ws", path_key: "d:/tmp/ws", created_at_ms: 1000 });
  for (const id of ["ses_1", "ses_2"]) {
    insert(db, "stream", { id, kind: "session", last_seq: 10 });
    insert(db, "session", {
      id,
      workspace_id: "ws_1",
      title: id,
      backend_id: "claude-bridge",
      model_id: "claude-haiku-5-5",
      features_json: "{}",
      policy_json: "{}",
      settings_json: "{}",
      state: "idle",
      created_at_ms: 1000,
      updated_at_ms: 2000,
    });
  }

  const run = (id, session_id, tier, backend_id, model_id, thinking_level, state, started_at_ms) =>
    insert(db, "run", {
      id,
      session_id,
      epoch_no: 1,
      tier,
      backend_id,
      model_id,
      thinking_level,
      state,
      budget_json: "{}",
      authorization_json: "{}",
      started_at_ms,
      ended_at_ms: started_at_ms + 500,
    });
  run("run_1a", "ses_1", "med", "claude-bridge", "claude-haiku-5-5", "low", "succeeded", 1000);
  run("run_1b", "ses_1", "high", "agy", "gemini-4-hydrogen", "high", "failed", 2000);
  run("run_2a", "ses_2", "low", "claude-bridge", "claude-haiku-5-5", "off", "succeeded", 3000);

  const usage = (id, run_id, finalized_at_ms, row) =>
    insert(db, "usage", {
      id,
      run_id,
      request_key: id,
      quota_bucket_id: "claude:weekly",
      source: "reported",
      native_json: "{}",
      cost_policy_json: "{}",
      finalized_at_ms,
      provider_id: "claude-bridge",
      model_id: "claude-haiku-5-5",
      ...row,
    });
  // Hit rate 800 of 1000. Without a total of its own, it is the sum of both cache writes.
  usage("u1", "run_1a", 1500, {
    purpose: "main",
    input_uncached: 100,
    cache_read: 800,
    cache_write_1h: 100,
    output_total: 50,
    reasoning_output_subset: 10,
  });
  // Hit rate 200 of 500.
  usage("u2", "run_1b", 2500, {
    purpose: "prefetch",
    provider_id: "agy",
    model_id: "gemini-4-hydrogen",
    input_uncached: 200,
    cache_read: 200,
    cache_write_5m: 100,
    cache_write_total: 100,
    output_total: 80,
    reasoning_output_subset: 20,
  });
  // Hit rate 450 of 500.
  usage("u3", "run_2a", 3500, {
    purpose: "cache_keepalive",
    input_uncached: 50,
    cache_read: 450,
    output_total: 10,
  });

  const seq = { global: 100, ses_1: 0, ses_2: 0 };
  const event = (stream_id, type, at_ms, run_id, payload) => {
    seq[stream_id] += 1;
    insert(db, "event", {
      event_id: `${stream_id}-${seq[stream_id]}`,
      stream_id,
      seq: seq[stream_id],
      type,
      event_version: 1,
      at_ms,
      run_id,
      payload_json: JSON.stringify(payload),
    });
  };
  event("ses_1", "effort.changed", 1100, "run_1a", { active_tier: "med" });
  event("ses_1", "context.activated", 1200, "run_1a", { reason: "rewind_squash" });
  event("ses_1", "provider.warning", 1300, "run_1a", { code: "AGY_HANDOFF_REBUILD" });
  event("ses_1", "decision.completed", 1350, "run_1a", { fallback: true });
  event("ses_1", "tool.state", 1400, "run_1a", { state: "completed", display: { body: "hello world" } });
  event("ses_1", "run.finished", 1500, "run_1a", { status: "succeeded" });
  event("ses_1", "run.finished", 2500, "run_1b", { status: "failed" });
  event("ses_1", "message.part", 1450, "run_1a", { kind: "text", text: "hi" });
  event("ses_2", "cache.keepalive", 3100, null, { hit: true });
  event("ses_2", "tool.state", 3200, "run_2a", { state: "failed", error: "boom", display: { body: "err" } });
  event("ses_2", "run.finished", 3500, "run_2a", { status: "succeeded" });
  event("global", "session.changed", 3600, null, { patch: { thinking: "high" } }); // not about one session
  db.close();
});

function record(...args) {
  const run = spawnSync(process.execPath, [script, ...args], { encoding: "utf8", windowsHide: true, timeout: 60_000 });
  assert.ifError(run.error);
  return run;
}
function report(...args) {
  const run = record("--db", dbPath, "--json", ...args);
  assert.equal(run.status, 0, run.stderr);
  return JSON.parse(run.stdout);
}
const near = (actual, expected) => assert.ok(Math.abs(actual - expected) < 1e-9, `${actual} is not ${expected}`);

test("tokens and hit rate cover all requests", () => {
  const { meta, overall, requests } = report();
  assert.equal(meta.total_requests, 3);
  assert.equal(overall.usage.input_uncached, 350);
  assert.equal(overall.usage.cache_read, 1450);
  assert.equal(overall.usage.cache_write_total, 200);
  assert.equal(overall.usage.output_total, 140);
  assert.equal(overall.usage.reasoning_output_subset, 30);
  near(overall.usage.cache_hit_rate, 1450 / 2000);
  assert.deepEqual(
    requests.map((request) => request.cache_hit_rate),
    [0.8, 0.4, 0.9],
  );
});

test("events are counted by what they mean, and types without a rule are listed", () => {
  const { meta, overall, unclassified_events } = report();
  assert.equal(meta.total_events, 11);
  assert.deepEqual(overall.events, {
    window_switch_count: 1,
    rewind_count: 1,
    keepalive_count: 1,
    model_or_tier_switch_count: 1,
    retry_count: 1,
    error_count: 2, // the failed tool and the failed run
    run_succeeded_count: 2,
    run_failed_count: 1,
    run_cancelled_count: 0,
    tool_result_chars: 14,
    tool_result_events_with_body: 2,
  });
  assert.deepEqual(unclassified_events, [{ type: "message.part", count: 1 }]);
});

test("--session keeps one session", () => {
  const { sessions, overall } = report("--session", "ses_1");
  assert.equal(sessions.length, 1);
  const [session] = sessions;
  assert.equal(session.session_id, "ses_1");
  assert.equal(overall.usage.request_count, 2);
  assert.equal(overall.usage.cache_read, 1000);
  near(overall.usage.cache_hit_rate, 1000 / 1500);
  assert.equal(session.by_purpose.main.request_count, 1);
  assert.equal(session.by_purpose.prefetch.request_count, 1);
  assert.equal(session.by_model["claude-haiku-5-5"].cache_read, 800);
  assert.equal(session.events.tool_result_chars, 11);
});

test("--since-ms leaves out what happened before", () => {
  const { meta, overall } = report("--since-ms", "3000");
  assert.equal(overall.usage.request_count, 1);
  assert.equal(overall.usage.cache_read, 450);
  assert.equal(meta.total_events, 3);
});

test("--out writes the text report to a file", () => {
  const file = path.join(directory, "report.md");
  const run = record("--db", dbPath, "--out", file);
  assert.equal(run.status, 0, run.stderr);
  assert.equal(run.stdout, "");
  const text = readFileSync(file, "utf8");
  assert.match(text, /Context Flight Recorder: offline report/);
  assert.match(text, /- Cache hit rate: 72\.50%/);
  assert.match(text, /### Session `ses_1`\n\n- Requests: 2 \| Cache hit rate: 66\.67%/);
  assert.match(text, /## Event types without a rule/);
  assert.match(text, /\| message\.part \| 1 \|/);
});

test("wrong options end with exit code 1 and say what is wrong", () => {
  for (const [args, message] of [
    [["--sesion", "ses_1"], /Unknown option '--sesion'/],
    [["--session", ""], /--session needs a value/],
    [["--since-ms", "yesterday"], /--since-ms is not a number: yesterday/],
  ]) {
    const run = record("--db", dbPath, ...args);
    assert.equal(run.status, 1);
    assert.match(run.stderr, message);
    assert.equal(run.stdout, "");
  }
});
