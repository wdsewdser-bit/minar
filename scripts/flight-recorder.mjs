#!/usr/bin/env node
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
/**
 * Context Flight Recorder (Offline Read-Only)
 * 只读分析 Harness SQLite 数据库中的 usage、run 与 event 数据。
 */
import { DatabaseSync } from "node:sqlite";
import { pathToFileURL } from "node:url";

export const DEFAULT_DB_PATH = path.join(os.homedir(), ".harness/data/database.sqlite");

/**
 * 基于真实数据库 SELECT type, count(*) FROM event GROUP BY type 分布定义的事件归类映射。
 * 未在此映射中命中任何指标归类的事件类型，将在报告末尾“未归类的事件类型及计数”中列出。
 */
export const EVENT_CATEGORY_MAPPING = {
  window_switch: {
    label: "换窗/新窗口",
    eventTypes: ["provider.warning", "context.activated"],
    rule: "provider.warning(code in ['AGY_HANDOFF_REBUILD', 'MODEL_SWITCH_CONTEXT_REBUILT']) 或 context.activated(reason 不含 revert/rewind/flashback)",
  },
  rewind: {
    label: "回退(rewind/flashback)",
    eventTypes: ["context.activated", "provider.warning"],
    rule: "context.activated(reason 为 revert/rewind_squash 或含 rewind/revert/flashback) 或 provider.warning(code == 'REWIND_RECOVERED')",
  },
  keepalive: {
    label: "保活(keepalive)",
    eventTypes: ["cache.keepalive"],
    rule: "event.type == 'cache.keepalive'",
  },
  model_or_tier_switch: {
    label: "模型或档位切换",
    eventTypes: ["effort.changed", "session.changed", "provider.warning"],
    rule: "effort.changed，或 session.changed(patch 含 explicit_model/active_tier/baseline_tier/thinking/auto_tier_selection)，或 provider.warning(code == 'MODEL_SWITCH_CONTEXT_REBUILT')",
  },
  retry: {
    label: "重试",
    eventTypes: ["provider.warning", "decision.completed"],
    rule: "provider.warning(code 含 RETRY 或 == 'SLUMP_GUARD_QUEUED') 或 decision.completed(fallback == true 或 rotated == true)",
  },
  error: {
    label: "错误",
    eventTypes: ["tool.state", "run.finished", "provider.warning", "cache.keepalive"],
    rule: "tool.state(state == 'failed' 或 error 非空)、run.finished(status in ['failed','cancelled'])、provider.warning(code 含 ERROR/FAIL/TIMEOUT)、cache.keepalive(error 非空)",
  },
  run_outcome: {
    label: "run 成功/失败",
    eventTypes: ["run.finished"],
    rule: "run.finished 按 payload.status ('succeeded' / 'failed' / 'cancelled') 计数",
  },
  tool_result: {
    label: "工具结果字符数",
    eventTypes: ["tool.state"],
    rule: "tool.state 中 payload.display.body 的字符长度之和",
  },
};

function safeJsonParse(raw) {
  if (!raw || typeof raw !== "string") return null;
  try {
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

function num(v) {
  return typeof v === "number" && Number.isFinite(v) ? v : 0;
}

export function calcCacheHitRate(cacheRead, inputUncached, cacheWriteTotal) {
  const cr = num(cacheRead);
  const iu = num(inputUncached);
  const cw = num(cacheWriteTotal);
  const denom = iu + cr + cw;
  if (denom <= 0) return null;
  return cr / denom;
}

function emptyBucket() {
  return {
    request_count: 0,
    input_uncached: 0,
    cache_read: 0,
    cache_write_5m: 0,
    cache_write_1h: 0,
    cache_write_total: 0,
    output_total: 0,
    reasoning_output_subset: 0,
    tokens_saved_by_squash: 0,
    cache_hit_rate: null,
  };
}

function accumulateBucket(bucket, row) {
  bucket.request_count += 1;
  bucket.input_uncached += num(row.input_uncached);
  bucket.cache_read += num(row.cache_read);
  bucket.cache_write_5m += num(row.cache_write_5m);
  bucket.cache_write_1h += num(row.cache_write_1h);
  bucket.cache_write_total += num(row.cache_write_total);
  bucket.output_total += num(row.output_total);
  bucket.reasoning_output_subset += num(row.reasoning_output_subset);
  bucket.tokens_saved_by_squash += num(row.tokens_saved_by_squash);
  bucket.cache_hit_rate = calcCacheHitRate(bucket.cache_read, bucket.input_uncached, bucket.cache_write_total);
}

function emptyEventStats() {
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

function classifyAndAccumulateEvent(ev, stats, unclassifiedCounts) {
  const payload = safeJsonParse(ev.payload_json) ?? {};
  const type = ev.type;
  let matched = false;

  if (type === "cache.keepalive") {
    stats.keepalive_count += 1;
    if (payload.error != null && payload.error !== "") {
      stats.error_count += 1;
    }
    matched = true;
  } else if (type === "effort.changed") {
    stats.model_or_tier_switch_count += 1;
    matched = true;
  } else if (type === "session.changed") {
    const patch = payload.patch;
    if (
      patch &&
      typeof patch === "object" &&
      ("explicit_model" in patch ||
        "active_tier" in patch ||
        "baseline_tier" in patch ||
        "thinking" in patch ||
        "auto_tier_selection" in patch)
    ) {
      stats.model_or_tier_switch_count += 1;
      matched = true;
    }
  } else if (type === "context.activated") {
    const reason = String(payload.reason ?? "").toLowerCase();
    if (
      reason === "revert" ||
      reason === "rewind_squash" ||
      reason.includes("rewind") ||
      reason.includes("revert") ||
      reason.includes("flashback")
    ) {
      stats.rewind_count += 1;
    } else {
      stats.window_switch_count += 1;
    }
    matched = true;
  } else if (type === "provider.warning") {
    const code = String(payload.code ?? "");
    if (code === "AGY_HANDOFF_REBUILD" || code === "MODEL_SWITCH_CONTEXT_REBUILT") {
      stats.window_switch_count += 1;
      if (code === "MODEL_SWITCH_CONTEXT_REBUILT") {
        stats.model_or_tier_switch_count += 1;
      }
      matched = true;
    } else if (code === "REWIND_RECOVERED") {
      stats.rewind_count += 1;
      matched = true;
    } else if (code === "SLUMP_GUARD_QUEUED" || code.includes("RETRY")) {
      stats.retry_count += 1;
      matched = true;
    } else if (code.includes("ERROR") || code.includes("FAIL") || code.includes("TIMEOUT")) {
      stats.error_count += 1;
      matched = true;
    }
  } else if (type === "decision.completed") {
    if (payload.fallback === true || payload.rotated === true) {
      stats.retry_count += 1;
      matched = true;
    }
  } else if (type === "run.finished") {
    const st = payload.status ?? payload.state ?? payload.reason;
    if (st === "succeeded") {
      stats.run_succeeded_count += 1;
    } else if (st === "failed") {
      stats.run_failed_count += 1;
      stats.error_count += 1;
    } else if (st === "cancelled") {
      stats.run_cancelled_count += 1;
      stats.error_count += 1;
    }
    matched = true;
  } else if (type === "tool.state") {
    if (payload.state === "failed" || (payload.error != null && payload.error !== "")) {
      stats.error_count += 1;
    }
    if (payload.display && typeof payload.display.body === "string") {
      stats.tool_result_chars += payload.display.body.length;
      stats.tool_result_events_with_body += 1;
    }
    matched = true;
  }

  if (!matched) {
    unclassifiedCounts.set(type, (unclassifiedCounts.get(type) ?? 0) + 1);
  }
}

export function generateFlightReport({ dbPath = DEFAULT_DB_PATH, sessionId = null, sinceMs = null } = {}) {
  const db = new DatabaseSync(dbPath, { readOnly: true });
  try {
    const usageWhere = [];
    const usageParams = [];
    if (sessionId) {
      usageWhere.push("r.session_id = ?");
      usageParams.push(sessionId);
    }
    if (sinceMs !== null && sinceMs !== undefined) {
      usageWhere.push("u.finalized_at_ms >= ?");
      usageParams.push(sinceMs);
    }
    const usageWhereSql = usageWhere.length > 0 ? `WHERE ${usageWhere.join(" AND ")}` : "";

    const usageRows = db
      .prepare(
        `SELECT
          u.id AS usage_id,
          u.run_id,
          u.request_key,
          u.quota_bucket_id,
          u.purpose,
          u.provider_id,
          COALESCE(u.model_id, r.model_id) AS model_id,
          u.source,
          u.input_uncached,
          u.cache_read,
          u.cache_write_5m,
          u.cache_write_1h,
          u.cache_write_total,
          u.output_total,
          u.reasoning_output_subset,
          u.tokens_saved_by_squash,
          u.native_json,
          u.finalized_at_ms,
          r.session_id,
          r.tier,
          r.thinking_level,
          r.backend_id,
          r.state AS run_state
        FROM usage u
        LEFT JOIN run r ON u.run_id = r.id
        ${usageWhereSql}
        ORDER BY u.finalized_at_ms ASC, u.id ASC`,
      )
      .all(...usageParams);

    const requests = usageRows.map((row) => {
      const native = safeJsonParse(row.native_json) ?? {};
      const cacheWriteTotal =
        row.cache_write_total !== null && row.cache_write_total !== undefined
          ? row.cache_write_total
          : (row.cache_write_5m ?? 0) + (row.cache_write_1h ?? 0);
      const prefixHash =
        native.prefix_hash ?? native.prefixHash ?? native.prefix?.hash ?? native.usage?.prefix_hash ?? null;

      return {
        usage_id: row.usage_id,
        finalized_at_ms: row.finalized_at_ms,
        timestamp_iso: new Date(row.finalized_at_ms).toISOString(),
        session_id: row.session_id ?? null,
        run_id: row.run_id,
        model_id: row.model_id ?? null,
        provider_id: row.provider_id ?? row.backend_id ?? null,
        tier: row.tier ?? null,
        thinking_level: row.thinking_level ?? null,
        purpose: row.purpose,
        source: row.source,
        input_uncached: num(row.input_uncached),
        cache_read: num(row.cache_read),
        cache_write_5m: num(row.cache_write_5m),
        cache_write_1h: num(row.cache_write_1h),
        cache_write_total: num(cacheWriteTotal),
        output_total: num(row.output_total),
        reasoning_output_subset: num(row.reasoning_output_subset),
        tokens_saved_by_squash: num(row.tokens_saved_by_squash),
        cache_hit_rate: calcCacheHitRate(row.cache_read, row.input_uncached, cacheWriteTotal),
        prefix_hash: prefixHash,
      };
    });

    const eventWhere = [];
    const eventParams = [];
    if (sessionId) {
      eventWhere.push("stream_id = ?");
      eventParams.push(sessionId);
    } else {
      eventWhere.push("stream_id != 'global'");
    }
    if (sinceMs !== null && sinceMs !== undefined) {
      eventWhere.push("at_ms >= ?");
      eventParams.push(sinceMs);
    }
    const eventWhereSql = eventWhere.length > 0 ? `WHERE ${eventWhere.join(" AND ")}` : "";

    const eventRows = db
      .prepare(
        `SELECT gseq, stream_id, type, at_ms, run_id, payload_json
        FROM event
        ${eventWhereSql}
        ORDER BY gseq ASC`,
      )
      .all(...eventParams);

    const sessionMap = new Map();
    const ensureSession = (sid) => {
      const key = sid ?? "(unknown)";
      if (!sessionMap.has(key)) {
        sessionMap.set(key, {
          session_id: key,
          usage: emptyBucket(),
          by_purpose: {},
          by_model: {},
          events: emptyEventStats(),
          first_ms: null,
          last_ms: null,
        });
      }
      return sessionMap.get(key);
    };

    const overallUsage = emptyBucket();
    for (const req of requests) {
      accumulateBucket(overallUsage, req);
      const s = ensureSession(req.session_id);
      accumulateBucket(s.usage, req);

      const pKey = req.purpose ?? "unknown";
      if (!s.by_purpose[pKey]) s.by_purpose[pKey] = emptyBucket();
      accumulateBucket(s.by_purpose[pKey], req);

      const mKey = req.model_id ?? "unknown";
      if (!s.by_model[mKey]) s.by_model[mKey] = emptyBucket();
      accumulateBucket(s.by_model[mKey], req);

      if (s.first_ms === null || req.finalized_at_ms < s.first_ms) s.first_ms = req.finalized_at_ms;
      if (s.last_ms === null || req.finalized_at_ms > s.last_ms) s.last_ms = req.finalized_at_ms;
    }

    const overallEvents = emptyEventStats();
    const unclassifiedCounts = new Map();
    for (const ev of eventRows) {
      const s = ensureSession(ev.stream_id);
      classifyAndAccumulateEvent(ev, s.events, unclassifiedCounts);
      // 同步累加到全局（避免重复计数未归类事件，单独传入临时 Map）
      classifyAndAccumulateEvent(ev, overallEvents, new Map());
      if (s.first_ms === null || ev.at_ms < s.first_ms) s.first_ms = ev.at_ms;
      if (s.last_ms === null || ev.at_ms > s.last_ms) s.last_ms = ev.at_ms;
    }

    const sessions = [...sessionMap.values()].sort((a, b) => (a.first_ms ?? 0) - (b.first_ms ?? 0));
    const unclassified_events = [...unclassifiedCounts.entries()]
      .map(([type, count]) => ({ type, count }))
      .sort((a, b) => b.count - a.count || a.type.localeCompare(b.type));

    return {
      meta: {
        db_path: dbPath,
        session_filter: sessionId,
        since_ms: sinceMs,
        generated_at_iso: new Date().toISOString(),
        total_requests: requests.length,
        total_events: eventRows.length,
        event_category_mapping: EVENT_CATEGORY_MAPPING,
      },
      overall: {
        usage: overallUsage,
        events: overallEvents,
      },
      sessions,
      requests,
      unclassified_events,
    };
  } finally {
    db.close();
  }
}

function fmtRate(r) {
  if (r === null || r === undefined) return "N/A";
  return `${(r * 100).toFixed(2)}%`;
}

function shortId(id, len = 12) {
  if (!id) return "-";
  return id.length > len ? `${id.slice(0, len)}…` : id;
}

export function formatMarkdown(report) {
  const lines = [];
  const { meta, overall, sessions, requests, unclassified_events } = report;

  lines.push("# Context Flight Recorder 离线观测报告");
  lines.push("");
  lines.push(`- 数据库: \`${meta.db_path}\``);
  lines.push(`- 会话过滤: ${meta.session_filter ? `\`${meta.session_filter}\`` : "全部"}`);
  lines.push(
    `- 起始时间 (since-ms): ${meta.since_ms !== null && meta.since_ms !== undefined ? `${meta.since_ms} (${new Date(meta.since_ms).toISOString()})` : "不限"}`,
  );
  lines.push(`- 请求总数: ${meta.total_requests}`);
  lines.push(`- 事件总数: ${meta.total_events}`);
  lines.push("");

  lines.push("## 全局观测汇总");
  lines.push("");
  const ou = overall.usage;
  lines.push(
    `- Token 合计: input_uncached=${ou.input_uncached}, cache_read=${ou.cache_read}, cache_write(5m/1h/total)=${ou.cache_write_5m}/${ou.cache_write_1h}/${ou.cache_write_total}, output=${ou.output_total}, reasoning=${ou.reasoning_output_subset}, squash_saved=${ou.tokens_saved_by_squash}`,
  );
  lines.push(`- 整体缓存命中率: ${fmtRate(ou.cache_hit_rate)}`);
  const oe = overall.events;
  lines.push(
    `- 事件观测计数: 换窗=${oe.window_switch_count}, 回退=${oe.rewind_count}, 保活=${oe.keepalive_count}, 模型/档位切换=${oe.model_or_tier_switch_count}, 重试=${oe.retry_count}, 错误=${oe.error_count}, run(成功/失败/取消)=${oe.run_succeeded_count}/${oe.run_failed_count}/${oe.run_cancelled_count}, 工具结果字符数=${oe.tool_result_chars} (含body事件=${oe.tool_result_events_with_body})`,
  );
  lines.push("");

  lines.push("## 按会话汇总");
  lines.push("");
  for (const s of sessions) {
    const u = s.usage;
    const e = s.events;
    lines.push(`### 会话 \`${s.session_id}\``);
    lines.push("");
    lines.push(`- 请求数: ${u.request_count} | 整体命中率: ${fmtRate(u.cache_hit_rate)}`);
    lines.push(
      `- Token 合计: input_uncached=${u.input_uncached}, cache_read=${u.cache_read}, cache_write(5m/1h/total)=${u.cache_write_5m}/${u.cache_write_1h}/${u.cache_write_total}, output=${u.output_total}, reasoning=${u.reasoning_output_subset}`,
    );
    lines.push(
      `- 事件计数: 换窗=${e.window_switch_count}, 回退=${e.rewind_count}, 保活=${e.keepalive_count}, 模型/档位切换=${e.model_or_tier_switch_count}, 重试=${e.retry_count}, 错误=${e.error_count}, run(成功/失败/取消)=${e.run_succeeded_count}/${e.run_failed_count}/${e.run_cancelled_count}, 工具结果字符数=${e.tool_result_chars}`,
    );

    const purposes = Object.entries(u ? s.by_purpose : {});
    if (purposes.length > 0) {
      lines.push("- 按 purpose 分组:");
      for (const [p, b] of purposes) {
        lines.push(
          `  - ${p}: req=${b.request_count}, in=${b.input_uncached}, cache_read=${b.cache_read}, cache_write=${b.cache_write_total}, out=${b.output_total}, 命中率=${fmtRate(b.cache_hit_rate)}`,
        );
      }
    }

    const models = Object.entries(s.by_model);
    if (models.length > 0) {
      lines.push("- 按模型分组:");
      for (const [m, b] of models) {
        lines.push(
          `  - ${m}: req=${b.request_count}, in=${b.input_uncached}, cache_read=${b.cache_read}, cache_write=${b.cache_write_total}, out=${b.output_total}, 命中率=${fmtRate(b.cache_hit_rate)}`,
        );
      }
    }
    lines.push("");
  }

  lines.push("## 每次请求明细");
  lines.push("");
  const hasPrefixHash = requests.some((r) => r.prefix_hash !== null);
  const headerCols = [
    "时间",
    "会话",
    "run",
    "模型",
    "tier/thinking",
    "purpose",
    "source",
    "input_uncached",
    "cache_read",
    "cache_write(5m/1h/total)",
    "output",
    "reasoning",
    "命中率",
  ];
  if (hasPrefixHash) headerCols.push("prefix_hash");
  lines.push(`| ${headerCols.join(" | ")} |`);
  lines.push(`| ${headerCols.map(() => "---").join(" | ")} |`);

  for (const r of requests) {
    const rowCols = [
      r.timestamp_iso,
      shortId(r.session_id),
      shortId(r.run_id, 18),
      r.model_id ?? "-",
      `${r.tier ?? "-"}/${r.thinking_level ?? "-"}`,
      r.purpose ?? "-",
      r.source ?? "-",
      String(r.input_uncached),
      String(r.cache_read),
      `${r.cache_write_5m}/${r.cache_write_1h}/${r.cache_write_total}`,
      String(r.output_total),
      String(r.reasoning_output_subset),
      fmtRate(r.cache_hit_rate),
    ];
    if (hasPrefixHash) rowCols.push(r.prefix_hash ?? "-");
    lines.push(`| ${rowCols.join(" | ")} |`);
  }
  lines.push("");

  lines.push("## 未归类的事件类型及计数");
  lines.push("");
  if (unclassified_events.length === 0) {
    lines.push("无未归类事件。");
  } else {
    lines.push("| 事件类型 | 计数 |");
    lines.push("| --- | --- |");
    for (const item of unclassified_events) {
      lines.push(`| ${item.type} | ${item.count} |`);
    }
  }
  lines.push("");

  return lines.join("\n");
}

function parseCliArgs(argv) {
  const opts = {
    dbPath: DEFAULT_DB_PATH,
    sessionId: null,
    sinceMs: null,
    outPath: null,
    json: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--db") {
      opts.dbPath = argv[++i];
      if (!opts.dbPath) throw new Error("--db 需要路径参数");
    } else if (arg === "--session") {
      opts.sessionId = argv[++i];
      if (!opts.sessionId) throw new Error("--session 需要会话 ID");
    } else if (arg === "--since-ms") {
      const raw = argv[++i];
      const n = Number(raw);
      if (!raw || !Number.isFinite(n)) throw new Error(`--since-ms 需要有效数字，收到: ${raw}`);
      opts.sinceMs = n;
    } else if (arg === "--out") {
      opts.outPath = argv[++i];
      if (!opts.outPath) throw new Error("--out 需要输出文件路径");
    } else if (arg === "--json") {
      opts.json = true;
    } else if (arg === "--help" || arg === "-h") {
      console.log(
        "Usage: node scripts/flight-recorder.mjs [--db <path>] [--session <id>] [--since-ms <n>] [--out <path>] [--json]",
      );
      process.exit(0);
    } else {
      throw new Error(`未知参数: ${arg}`);
    }
  }
  return opts;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  try {
    const opts = parseCliArgs(process.argv.slice(2));
    const report = generateFlightReport(opts);
    const output = opts.json ? JSON.stringify(report, null, 2) : formatMarkdown(report);
    if (opts.outPath) {
      fs.writeFileSync(opts.outPath, output, "utf8");
    } else {
      process.stdout.write(output + "\n");
    }
  } catch (err) {
    console.error(`[flight-recorder] 错误: ${err.message}`);
    process.exit(1);
  }
}
