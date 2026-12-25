import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../..");
const MIGRATIONS_DIR = path.join(REPO_ROOT, "crates", "store", "migrations");
const SCRIPT_PATH = path.join(__dirname, "../flight-recorder.mjs");

function buildTestDb(dbPath) {
  const db = new DatabaseSync(dbPath);
  const files = fs
    .readdirSync(MIGRATIONS_DIR)
    .filter((f) => f.endsWith(".sql"))
    .sort();
  assert.ok(files.length >= 10, "应加载全部迁移 SQL 文件");
  // Mirror crates/store/src/migrate.rs: table rebuilds (e.g. 0032) need foreign keys off and
  // legacy_alter_table on, so views such as team_cards keep referencing the replaced table.
  db.exec("PRAGMA foreign_keys = OFF; PRAGMA legacy_alter_table = ON;");
  for (const file of files) {
    const sql = fs.readFileSync(path.join(MIGRATIONS_DIR, file), "utf8");
    db.exec(sql);
  }
  db.exec("PRAGMA legacy_alter_table = OFF; PRAGMA foreign_keys = ON;");

  // 基础外键依赖：workspace -> stream -> session -> run -> usage / event
  db.prepare("INSERT INTO workspace (id, path_display, path_key, created_at_ms) VALUES (?, ?, ?, ?)").run(
    "ws_1",
    "D:/tmp/ws",
    "d:/tmp/ws",
    1000,
  );

  const insStream = db.prepare("INSERT INTO stream (id, kind, last_seq) VALUES (?, 'session', ?)");
  insStream.run("ses_1", 10);
  insStream.run("ses_2", 10);

  const insSession = db.prepare(
    "INSERT INTO session (id, workspace_id, title, backend_id, model_id, features_json, policy_json, settings_json, state, created_at_ms, updated_at_ms) VALUES (?, 'ws_1', ?, 'claude-bridge', 'claude-haiku-5-5', '{}', '{}', '{}', 'idle', 1000, 2000)",
  );
  insSession.run("ses_1", "Session One");
  insSession.run("ses_2", "Session Two");

  const insRun = db.prepare(
    "INSERT INTO run (id, session_id, epoch_no, tier, backend_id, model_id, thinking_level, state, budget_json, authorization_json, started_at_ms, ended_at_ms) VALUES (?, ?, 1, ?, ?, ?, ?, ?, '{}', '{}', ?, ?)",
  );
  insRun.run("run_1a", "ses_1", "med", "claude-bridge", "claude-haiku-5-5", "low", "succeeded", 1000, 1500);
  insRun.run("run_1b", "ses_1", "high", "agy", "gemini-4-hydrogen", "high", "failed", 2000, 2500);
  insRun.run("run_2a", "ses_2", "low", "claude-bridge", "claude-haiku-5-5", "off", "succeeded", 3000, 3500);

  const insUsage = db.prepare(
    `INSERT INTO usage (
      id, run_id, request_key, quota_bucket_id, source,
      input_uncached, cache_write_5m, cache_write_1h, cache_read,
      output_total, reasoning_output_subset, tokens_saved_by_squash,
      native_json, cost_policy_json, finalized_at_ms,
      purpose, provider_id, model_id, cache_write_total
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '{}', ?, ?, ?, ?, ?)`,
  );

  // ses_1 请求 1: main, claude-haiku-5-5 -> in=100, cr=800, cw=100 (denom=1000, hit=0.8)
  insUsage.run(
    "u1",
    "run_1a",
    "rk1",
    "claude:weekly",
    "reported",
    100,
    0,
    100,
    800,
    50,
    10,
    0,
    JSON.stringify({ prefix_hash: "px_abc" }),
    1500,
    "main",
    "claude-bridge",
    "claude-haiku-5-5",
    100,
  );
  // ses_1 请求 2: prefetch, gemini-4-hydrogen -> in=200, cr=200, cw=100 (denom=500, hit=0.4)
  insUsage.run(
    "u2",
    "run_1b",
    "rk2",
    "agy:gemini",
    "estimated",
    200,
    100,
    0,
    200,
    80,
    20,
    30,
    "{}",
    2500,
    "prefetch",
    "agy",
    "gemini-4-hydrogen",
    100,
  );
  // ses_2 请求 3: cache_keepalive, claude-haiku-5-5 -> in=50, cr=450, cw=0 (denom=500, hit=0.9)
  insUsage.run(
    "u3",
    "run_2a",
    "rk3",
    "claude:weekly",
    "reported",
    50,
    0,
    0,
    450,
    10,
    0,
    0,
    "{}",
    3500,
    "cache_keepalive",
    "claude-bridge",
    "claude-haiku-5-5",
    0,
  );

  const insEvent = db.prepare(
    "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, run_id, payload_json) VALUES (?, ?, ?, ?, 1, ?, ?, ?)",
  );
  // ses_1 事件
  insEvent.run("e1", "ses_1", 1, "effort.changed", 1100, "run_1a", JSON.stringify({ active_tier: "med" }));
  insEvent.run("e2", "ses_1", 2, "context.activated", 1200, "run_1a", JSON.stringify({ reason: "rewind_squash" }));
  insEvent.run("e3", "ses_1", 3, "provider.warning", 1300, "run_1a", JSON.stringify({ code: "AGY_HANDOFF_REBUILD" }));
  insEvent.run("e4", "ses_1", 4, "decision.completed", 1350, "run_1a", JSON.stringify({ fallback: true }));
  insEvent.run(
    "e5",
    "ses_1",
    5,
    "tool.state",
    1400,
    "run_1a",
    JSON.stringify({ state: "completed", display: { body: "hello world" } }),
  ); // 11 chars
  insEvent.run("e6", "ses_1", 6, "run.finished", 1500, "run_1a", JSON.stringify({ status: "succeeded" }));
  insEvent.run("e7", "ses_1", 7, "run.finished", 2500, "run_1b", JSON.stringify({ status: "failed" }));
  insEvent.run("e8", "ses_1", 8, "message.part", 1450, "run_1a", JSON.stringify({ kind: "text", text: "hi" }));

  // ses_2 事件
  insEvent.run("e9", "ses_2", 1, "cache.keepalive", 3100, null, JSON.stringify({ hit: true }));
  insEvent.run(
    "e10",
    "ses_2",
    2,
    "tool.state",
    3200,
    "run_2a",
    JSON.stringify({ state: "failed", error: "boom", display: { body: "err" } }),
  ); // 3 chars
  insEvent.run("e11", "ses_2", 3, "run.finished", 3500, "run_2a", JSON.stringify({ status: "succeeded" }));

  db.close();
}

test("flight-recorder CLI JSON 与 --session / --since-ms / Markdown 验证", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "flight-rec-test-"));
  const dbPath = path.join(tmpDir, "test.sqlite");
  try {
    buildTestDb(dbPath);

    // 1. 全量 JSON 模式
    const rawAll = execFileSync(process.execPath, [SCRIPT_PATH, "--db", dbPath, "--json"], { encoding: "utf8" });
    const reportAll = JSON.parse(rawAll);

    assert.equal(reportAll.meta.total_requests, 3);
    assert.equal(reportAll.meta.total_events, 11);
    assert.equal(reportAll.overall.usage.input_uncached, 350);
    assert.equal(reportAll.overall.usage.cache_read, 1450);
    assert.equal(reportAll.overall.usage.cache_write_total, 200);
    assert.equal(reportAll.overall.usage.output_total, 140);
    assert.equal(reportAll.overall.usage.reasoning_output_subset, 30);
    // 1450 / (350 + 1450 + 200) = 1450 / 2000 = 0.725
    assert.ok(Math.abs(reportAll.overall.usage.cache_hit_rate - 0.725) < 1e-9);

    assert.equal(reportAll.requests[0].prefix_hash, "px_abc");

    // 全局事件计数
    assert.equal(reportAll.overall.events.window_switch_count, 1);
    assert.equal(reportAll.overall.events.rewind_count, 1);
    assert.equal(reportAll.overall.events.keepalive_count, 1);
    assert.equal(reportAll.overall.events.model_or_tier_switch_count, 1);
    assert.equal(reportAll.overall.events.retry_count, 1);
    assert.equal(reportAll.overall.events.error_count, 2); // tool.state failed + run.finished failed
    assert.equal(reportAll.overall.events.run_succeeded_count, 2);
    assert.equal(reportAll.overall.events.run_failed_count, 1);
    assert.equal(reportAll.overall.events.tool_result_chars, 14); // 11 + 3
    assert.deepEqual(reportAll.unclassified_events, [{ type: "message.part", count: 1 }]);

    // 2. --session ses_1 过滤
    const rawSes1 = execFileSync(process.execPath, [SCRIPT_PATH, "--db", dbPath, "--session", "ses_1", "--json"], {
      encoding: "utf8",
    });
    const reportSes1 = JSON.parse(rawSes1);
    assert.equal(reportSes1.sessions.length, 1);
    assert.equal(reportSes1.sessions[0].session_id, "ses_1");
    assert.equal(reportSes1.overall.usage.request_count, 2);
    assert.equal(reportSes1.overall.usage.cache_read, 1000);
    // 1000 / (300 + 1000 + 200) = 1000 / 1500
    assert.ok(Math.abs(reportSes1.overall.usage.cache_hit_rate - 1000 / 1500) < 1e-9);
    assert.equal(reportSes1.sessions[0].by_purpose.main.request_count, 1);
    assert.equal(reportSes1.sessions[0].by_purpose.prefetch.request_count, 1);
    assert.equal(reportSes1.sessions[0].by_model["claude-haiku-5-5"].cache_read, 800);
    assert.equal(reportSes1.sessions[0].events.tool_result_chars, 11);

    // 3. --since-ms 过滤
    const rawSince = execFileSync(process.execPath, [SCRIPT_PATH, "--db", dbPath, "--since-ms", "3000", "--json"], {
      encoding: "utf8",
    });
    const reportSince = JSON.parse(rawSince);
    assert.equal(reportSince.overall.usage.request_count, 1);
    assert.equal(reportSince.overall.usage.cache_read, 450);

    // 4. Markdown 模式输出到 --out
    const mdOut = path.join(tmpDir, "report.md");
    execFileSync(process.execPath, [SCRIPT_PATH, "--db", dbPath, "--out", mdOut], { encoding: "utf8" });
    const md = fs.readFileSync(mdOut, "utf8");
    assert.match(md, /Context Flight Recorder 离线观测报告/);
    assert.match(md, /未归类的事件类型及计数/);
    assert.match(md, /message\.part/);
  } finally {
    // Windows may hold the SQLite file briefly after close (indexer/AV); retry, and never mask the test result.
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
    } catch {}
  }
});
