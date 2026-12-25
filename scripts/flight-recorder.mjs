#!/usr/bin/env node
// Reports from the database of a server (read-only, it may be running) what the requests cost, how much of the prompts
// came from the cache, and what happened in the sessions in between.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { parseArgs } from "node:util";
import { isMain } from "../bridge/is-main.mjs";

const USAGE =
  "Usage: node scripts/flight-recorder.mjs [--db <path>] [--session <id>] [--since-ms <n>] [--out <path>] [--json]";
const DEFAULT_DB_PATH = path.join(os.homedir(), ".harness/data/database.sqlite");

const TOKEN_COUNTS = [
  "input_uncached",
  "cache_read",
  "cache_write_5m",
  "cache_write_1h",
  "cache_write_total",
  "output_total",
  "reasoning_output_subset",
];

function emptyUsage() {
  const tokens = Object.fromEntries(TOKEN_COUNTS.map((name) => [name, 0]));
  return { request_count: 0, ...tokens, cache_hit_rate: null };
}

function addRequest(usage, request) {
  usage.request_count += 1;
  for (const name of TOKEN_COUNTS) usage[name] += request[name];
  usage.cache_hit_rate = cacheHitRate(usage);
}

/** The part of the prompt tokens that came from the cache; null without any. */
function cacheHitRate({ input_uncached, cache_read, cache_write_total }) {
  const prompt = input_uncached + cache_read + cache_write_total;
  return prompt > 0 ? cache_read / prompt : null;
}

function emptyEventCounts() {
  return {
    window_switch_count: 0,
    rewind_count: 0,
    keepalive_count: 0,
    model_or_tier_switch_count: 0,
    retry_count: 0,
    error_count: 0,
    run_succeeded_count: 0,
    run_failed_count: 0,
    run_cancelled_count: 0,
    tool_result_chars: 0,
    tool_result_events_with_body: 0,
  };
}

const MODEL_OR_TIER_SETTINGS = ["explicit_model", "active_tier", "baseline_tier", "thinking", "auto_tier_selection"];
const hasError = (payload) => payload.error != null && payload.error !== "";

/** What an event of each type counts as. A rule returns false for an event that it leaves out. */
const EVENT_RULES = {
  "cache.keepalive"(payload, counts) {
    counts.keepalive_count += 1;
    if (hasError(payload)) counts.error_count += 1;
  },
  "context.activated"(payload, counts) {
    if (/rewind|revert|flashback/i.test(payload.reason ?? "")) counts.rewind_count += 1;
    else counts.window_switch_count += 1;
  },
  "decision.completed"(payload, counts) {
    if (payload.fallback !== true && payload.rotated !== true) return false;
    counts.retry_count += 1;
  },
  "effort.changed"(_payload, counts) {
    counts.model_or_tier_switch_count += 1;
  },
  "provider.warning"(payload, counts) {
    const code = String(payload.code ?? "");
    if (code === "AGY_HANDOFF_REBUILD") {
      counts.window_switch_count += 1;
    } else if (code === "MODEL_SWITCH_CONTEXT_REBUILT") {
      counts.window_switch_count += 1;
      counts.model_or_tier_switch_count += 1;
    } else if (code === "REWIND_RECOVERED") {
      counts.rewind_count += 1;
    } else if (code === "SLUMP_GUARD_QUEUED" || code.includes("RETRY")) {
      counts.retry_count += 1;
    } else if (/ERROR|FAIL|TIMEOUT/.test(code)) {
      counts.error_count += 1;
    } else {
      return false;
    }
  },
  "run.finished"(payload, counts) {
    const status = payload.status ?? payload.state ?? payload.reason;
    if (!["succeeded", "failed", "cancelled"].includes(status)) return;
    counts[`run_${status}_count`] += 1;
    if (status !== "succeeded") counts.error_count += 1;
  },
  "session.changed"({ patch }, counts) {
    if (!patch || typeof patch !== "object" || !MODEL_OR_TIER_SETTINGS.some((name) => name in patch)) return false;
    counts.model_or_tier_switch_count += 1;
  },
  "tool.state"(payload, counts) {
    if (payload.state === "failed" || hasError(payload)) counts.error_count += 1;
    if (typeof payload.display?.body === "string") {
      counts.tool_result_chars += payload.display.body.length;
      counts.tool_result_events_with_body += 1;
    }
  },
};

/** The WHERE clause and the parameters of the filters that have a value. */
function where(filters) {
  const used = filters.filter(([, value]) => value != null);
  const conditions = used.map(([condition]) => condition).join(" AND ");
  return { sql: conditions && `WHERE ${conditions}`, values: used.map(([, value]) => value) };
}

function readRequests(db, { sessionId, sinceMs }) {
  const filter = where([
    ["r.session_id = ?", sessionId],
    ["u.finalized_at_ms >= ?", sinceMs],
  ]);
  const rows = db
    .prepare(
      `SELECT
        u.id AS usage_id,
        u.finalized_at_ms,
        r.session_id,
        u.run_id,
        COALESCE(u.model_id, r.model_id) AS model_id,
        COALESCE(u.provider_id, r.backend_id) AS provider_id,
        r.tier,
        r.thinking_level,
        u.purpose,
        u.source,
        COALESCE(u.input_uncached, 0) AS input_uncached,
        COALESCE(u.cache_read, 0) AS cache_read,
        COALESCE(u.cache_write_5m, 0) AS cache_write_5m,
        COALESCE(u.cache_write_1h, 0) AS cache_write_1h,
        COALESCE(u.cache_write_total, COALESCE(u.cache_write_5m, 0) + COALESCE(u.cache_write_1h, 0)) AS cache_write_total,
        COALESCE(u.output_total, 0) AS output_total,
        COALESCE(u.reasoning_output_subset, 0) AS reasoning_output_subset
      FROM usage u
      LEFT JOIN run r ON u.run_id = r.id
      ${filter.sql}
      ORDER BY u.finalized_at_ms, u.id`,
    )
    .all(...filter.values);
  return rows.map(({ usage_id, finalized_at_ms, ...row }) => ({
    usage_id,
    finalized_at_ms,
    timestamp_iso: new Date(finalized_at_ms).toISOString(),
    ...row,
    cache_hit_rate: cacheHitRate(row),
  }));
}

/** Yields one event after the other: together they can be larger than the memory. */
function readEvents(db, { sessionId, sinceMs }) {
  const filter = where([
    [sessionId ? "stream_id = ?" : "stream_id != ?", sessionId ?? "global"],
    ["at_ms >= ?", sinceMs],
  ]);
  const counted = Object.keys(EVENT_RULES);
  return db
    .prepare(
      `SELECT stream_id, type, at_ms, CASE WHEN type IN (${counted.map(() => "?")}) THEN payload_json END AS payload_json
      FROM event
      ${filter.sql}
      ORDER BY gseq`,
    )
    .iterate(...counted, ...filter.values);
}

/** Adds the event to the counts and returns whether a rule wanted it. */
function countEvent(event, counts) {
  const rule = EVENT_RULES[event.type];
  if (!rule) return false;
  let payload;
  try {
    payload = JSON.parse(event.payload_json);
  } catch {} // counted by its type alone
  return rule(payload ?? {}, counts) !== false;
}

function entry(map, key, create) {
  if (!map.has(key)) map.set(key, create());
  return map.get(key);
}

export function generateFlightReport({ dbPath = DEFAULT_DB_PATH, sessionId = null, sinceMs = null } = {}) {
  const db = new DatabaseSync(dbPath, { readOnly: true });
  try {
    const sessions = new Map();
    const visit = (id, atMs) => {
      const key = id ?? "(unknown)";
      const session = entry(sessions, key, () => ({
        session_id: key,
        usage: emptyUsage(),
        by_purpose: new Map(),
        by_model: new Map(),
        events: emptyEventCounts(),
        first_ms: atMs,
        last_ms: atMs,
      }));
      session.first_ms = Math.min(session.first_ms, atMs);
      session.last_ms = Math.max(session.last_ms, atMs);
      return session;
    };

    const usage = emptyUsage();
    const requests = readRequests(db, { sessionId, sinceMs });
    for (const request of requests) {
      const session = visit(request.session_id, request.finalized_at_ms);
      addRequest(usage, request);
      addRequest(session.usage, request);
      addRequest(entry(session.by_purpose, request.purpose ?? "unknown", emptyUsage), request);
      addRequest(entry(session.by_model, request.model_id ?? "unknown", emptyUsage), request);
    }

    let totalEvents = 0;
    const unclassified = new Map();
    for (const event of readEvents(db, { sessionId, sinceMs })) {
      totalEvents += 1;
      const session = visit(event.stream_id, event.at_ms);
      if (!countEvent(event, session.events)) unclassified.set(event.type, (unclassified.get(event.type) ?? 0) + 1);
    }

    const events = emptyEventCounts();
    for (const session of sessions.values()) {
      for (const name of Object.keys(events)) events[name] += session.events[name];
    }

    return {
      meta: {
        db_path: dbPath,
        session_filter: sessionId,
        since_ms: sinceMs,
        generated_at_iso: new Date().toISOString(),
        total_requests: requests.length,
        total_events: totalEvents,
      },
      overall: { usage, events },
      sessions: [...sessions.values()]
        .sort((a, b) => a.first_ms - b.first_ms)
        .map((session) => ({
          ...session,
          by_purpose: Object.fromEntries(session.by_purpose),
          by_model: Object.fromEntries(session.by_model),
        })),
      requests,
      unclassified_events: [...unclassified]
        .map(([type, count]) => ({ type, count }))
        .sort((a, b) => b.count - a.count || a.type.localeCompare(b.type)),
    };
  } finally {
    db.close();
  }
}

const percent = (rate) => (rate === null ? "N/A" : `${(rate * 100).toFixed(2)}%`);
const shorten = (id, length) => (id && id.length > length ? `${id.slice(0, length)}…` : id || "-");

const tokenTotals = (u) =>
  `- Tokens: input_uncached=${u.input_uncached}, cache_read=${u.cache_read}, cache_write(5m/1h/total)=${u.cache_write_5m}/${u.cache_write_1h}/${u.cache_write_total}, output=${u.output_total}, reasoning=${u.reasoning_output_subset}`;

const eventCounts = (e) =>
  `window_switches=${e.window_switch_count}, rewinds=${e.rewind_count}, keepalives=${e.keepalive_count}, model_or_tier_switches=${e.model_or_tier_switch_count}, retries=${e.retry_count}, errors=${e.error_count}, runs(succeeded/failed/cancelled)=${e.run_succeeded_count}/${e.run_failed_count}/${e.run_cancelled_count}, tool_result_chars=${e.tool_result_chars}`;

function groups(title, usageByName) {
  const lines = Object.entries(usageByName).map(
    ([name, u]) =>
      `  - ${name}: req=${u.request_count}, in=${u.input_uncached}, cache_read=${u.cache_read}, cache_write=${u.cache_write_total}, out=${u.output_total}, hit_rate=${percent(u.cache_hit_rate)}`,
  );
  return lines.length > 0 ? [title, ...lines] : [];
}

function table(headers, rows) {
  return [headers, headers.map(() => "---"), ...rows].map((cells) => `| ${cells.join(" | ")} |`);
}

const REQUEST_COLUMNS = {
  time: (r) => r.timestamp_iso,
  session: (r) => shorten(r.session_id, 12),
  run: (r) => shorten(r.run_id, 18),
  model: (r) => r.model_id ?? "-",
  "tier/thinking": (r) => `${r.tier ?? "-"}/${r.thinking_level ?? "-"}`,
  purpose: (r) => r.purpose ?? "-",
  source: (r) => r.source ?? "-",
  input_uncached: (r) => r.input_uncached,
  cache_read: (r) => r.cache_read,
  "cache_write(5m/1h/total)": (r) => `${r.cache_write_5m}/${r.cache_write_1h}/${r.cache_write_total}`,
  output: (r) => r.output_total,
  reasoning: (r) => r.reasoning_output_subset,
  hit_rate: (r) => percent(r.cache_hit_rate),
};

function summary({ meta, overall }) {
  const since = meta.since_ms === null ? "no limit" : `${meta.since_ms} (${new Date(meta.since_ms).toISOString()})`;
  return [
    "# Context Flight Recorder: offline report",
    "",
    `- Database: \`${meta.db_path}\``,
    `- Session filter: ${meta.session_filter ? `\`${meta.session_filter}\`` : "none"}`,
    `- Since (since-ms): ${since}`,
    `- Requests: ${meta.total_requests}`,
    `- Events: ${meta.total_events}`,
    "",
    "## All sessions",
    "",
    tokenTotals(overall.usage),
    `- Cache hit rate: ${percent(overall.usage.cache_hit_rate)}`,
    `- Event counts: ${eventCounts(overall.events)} (with_body=${overall.events.tool_result_events_with_body})`,
  ];
}

function sessionSummary({ session_id, usage, events, by_purpose, by_model }) {
  return [
    `### Session \`${session_id}\``,
    "",
    `- Requests: ${usage.request_count} | Cache hit rate: ${percent(usage.cache_hit_rate)}`,
    tokenTotals(usage),
    `- Event counts: ${eventCounts(events)}`,
    ...groups("- By purpose:", by_purpose),
    ...groups("- By model:", by_model),
    "",
  ];
}

export function formatMarkdown(report) {
  const columns = Object.values(REQUEST_COLUMNS);
  const requests = report.requests.map((request) => columns.map((cell) => cell(request)));
  const unclassified = report.unclassified_events.map(({ type, count }) => [type, count]);
  return [
    summary(report),
    ["", "## Every session", ""],
    report.sessions.flatMap(sessionSummary),
    ["## Every request", ""],
    table(Object.keys(REQUEST_COLUMNS), requests),
    ["", "## Event types without a rule", ""],
    unclassified.length > 0 ? table(["type", "count"], unclassified) : ["None."],
    [""],
  ]
    .flat()
    .join("\n");
}

function readOptions(args) {
  const { values } = parseArgs({
    args,
    options: {
      db: { type: "string", default: DEFAULT_DB_PATH },
      session: { type: "string" },
      "since-ms": { type: "string" },
      out: { type: "string" },
      json: { type: "boolean" },
      help: { type: "boolean", short: "h" },
    },
  });
  for (const [name, value] of Object.entries(values)) if (value === "") throw new Error(`--${name} needs a value`);
  const since = values["since-ms"];
  if (since !== undefined && !Number.isFinite(Number(since))) throw new Error(`--since-ms is not a number: ${since}`);
  return { ...values, sinceMs: since === undefined ? null : Number(since) };
}

function main(args) {
  const { db, session = null, sinceMs, out, json, help } = readOptions(args);
  if (help) return console.log(USAGE);
  const report = generateFlightReport({ dbPath: db, sessionId: session, sinceMs });
  const output = json ? JSON.stringify(report, null, 2) : formatMarkdown(report);
  if (out) fs.writeFileSync(out, output);
  else process.stdout.write(output + "\n");
}

if (isMain(import.meta.url)) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(`[flight-recorder] error: ${error.message}`);
    process.exitCode = 1;
  }
}
