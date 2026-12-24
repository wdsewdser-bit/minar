// Private transport between Claude's awaited SDK tool hooks and the Harness actor.
import { realpathSync } from "node:fs";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";

// Match axum's default Json request-body limit on the /mcp/window route.
const WINDOW_JSON_LIMIT = 2 * 1024 * 1024;

// claude_bridge.rs puts the effective request first, then native_images emits
// origin text (including tool paths) interleaved with the actual images.
// Replace only that first request. Never rewrite the live or fallback prompt.
export function handoffPrompt(prepared, original) {
  if (!Array.isArray(original)) return prepared;
  const attachments = original.slice(original[0]?.type === "text" ? 1 : 0);
  const seen = new Map(),
    references = [];
  for (const block of attachments) {
    if (block.type !== "image") continue;
    const position = references.length + 1;
    const { source } = block;
    // Only plain validated base64 blocks are interchangeable. Unknown metadata
    // may change the meaning of an occurrence and cannot be moved to a reference.
    if (Object.keys(block).length !== 2 || Object.keys(source).length !== 3) {
      references.push(position);
      continue;
    }
    // Compare exact canonical base64 within each MIME type. No decoding, hash
    // collisions, or extra copies of large image strings.
    if (!seen.has(source.media_type)) seen.set(source.media_type, new Map());
    const byData = seen.get(source.media_type);
    if (!byData.has(source.data)) byData.set(source.data, position);
    references.push(byData.get(source.data));
  }
  if (!references.length) return prepared;
  const prompt = [{ type: "text", text: prepared }];
  if (references.every((n, i) => n === i + 1)) return [...prompt, ...attachments];
  let position = 0;
  for (const block of attachments) {
    if (block.type === "text") {
      prompt.push(block);
      continue;
    }
    const first = references[position++];
    prompt.push({
      type: "text",
      text:
        first === position ? `[Original image #${position}]` : `[Original image #${position}: same bytes as #${first}]`,
    });
    if (first === position) prompt.push(block);
  }
  return prompt;
}

export function windowClient(config, mcp, hostCall = (work) => work()) {
  const token = mcp?.harness?.env?.HARNESS_MCP_TOKEN;
  if (!config?.nonce || !token || !config.endpoint || !config.catalog_id) return null;
  const call = async (op, args = {}) => {
    let body = JSON.stringify({ op, ...args });
    // Telemetry must not turn an otherwise valid activation into a 413.
    if (
      op === "commit" &&
      args.first_sdk_request !== undefined &&
      Buffer.byteLength(body, "utf8") > WINDOW_JSON_LIMIT
    ) {
      const { first_sdk_request: _metrics, ...legacy } = args;
      body = JSON.stringify({ op, ...legacy });
    }
    const res = await fetch(config.endpoint, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-harness-mcp-token": token,
        "x-harness-window-nonce": config.nonce,
      },
      body,
      // A commit may be durable even if its reply is lost. The caller retries it idempotently.
      signal: AbortSignal.timeout(op === "commit" ? 30_000 : 12_000),
    });
    const result = await res.json();
    if (res.status === 409) throw new WindowRejected(result.error || "Window operation rejected");
    if (!res.ok) throw new Error("Window control HTTP " + res.status);
    return result;
  };
  const servers = Object.fromEntries(
    Object.entries(mcp).map(([name, server]) => [
      name,
      { ...server, env: { ...server.env, HARNESS_MCP_CATALOG: config.catalog_id } },
    ]),
  );
  return { call: (op, args) => hostCall(() => call(op, args)), servers };
}

export class WindowRejected extends Error {}

/** Why the Harness declined a switch; null when an older host answers only {switch:false}. */
export function declineReason(plan) {
  return (
    [plan.reason, plan.switch_rejected, plan.ledger_rejected].find((text) => typeof text === "string" && text.trim()) ??
    ["budget_exhausted", "need_ledger"].find((flag) => plan[flag] === true) ??
    null
  );
}

/** Last native request's input size when the host has no stored usage. */
export async function transcriptTokens(sessionId, env, cwd = process.cwd(), transcriptPath) {
  if (!/^[\w-]+$/.test(sessionId)) return 0;
  const name = sessionId + ".jsonl";
  let file = transcriptPath;
  if (!file) {
    const config = env?.CLAUDE_CONFIG_DIR || process.env.CLAUDE_CONFIG_DIR || path.join(os.homedir(), ".claude");
    let project = path.resolve(cwd);
    try {
      project = realpathSync.native(project);
    } catch {
      /* fallback to the supplied cwd */
    }
    file = path.join(config, "projects", project.replace(/[^a-zA-Z0-9]/g, "-"), name);
  }
  if (path.basename(file) !== name) return 0;
  const fd = await fs.open(file, "r").catch(() => null);
  if (!fd) return 0;
  try {
    let { size: end } = await fd.stat();
    const floor = Math.max(0, end - 8 * 1024 * 1024);
    const chunk = Buffer.allocUnsafe(64 * 1024);
    let fragments = [];
    const tokens = (prefix) => {
      const bytes = fragments.length ? Buffer.concat([prefix, ...fragments.reverse()]) : prefix;
      fragments = [];
      const line = bytes.toString("utf8");
      if (!line.includes('"usage"')) return 0;
      let row;
      try {
        row = JSON.parse(line);
      } catch {
        return 0;
      }
      if (row.type !== "assistant" || row.isSidechain || (row.sessionId && row.sessionId !== sessionId)) return 0;
      return requestSample({ ...row, session_id: sessionId, parent_tool_use_id: null })?.tokens ?? 0;
    };
    while (end > floor) {
      const start = Math.max(floor, end - chunk.length);
      const length = end - start;
      const { bytesRead } = await fd.read(chunk, 0, length, start);
      if (bytesRead !== length) return 0;
      const bytes = chunk.subarray(0, length);
      let lineEnd = length;
      for (let i = length - 1; i >= 0; --i) {
        if (bytes[i] !== 10) continue;
        const n = tokens(bytes.subarray(i + 1, lineEnd));
        if (n) return n;
        lineEnd = i;
      }
      if (lineEnd) fragments.push(Buffer.from(bytes.subarray(0, lineEnd)));
      end = start;
    }
    return floor === 0 ? tokens(Buffer.alloc(0)) : 0;
  } catch {
    return 0;
  } finally {
    await fd.close().catch(() => {});
  }
}

export function requestSample(frame) {
  if (frame?.parent_tool_use_id || !frame?.session_id) return null;
  const message =
    frame.type === "stream_event" && frame.event?.type === "message_start"
      ? frame.event.message
      : frame.type === "assistant"
        ? frame.message
        : null;
  if (!message?.id || message.model === "<synthetic>" || !Number.isSafeInteger(message.usage?.input_tokens))
    return null;
  const usage = message.usage;
  const tokens =
    (usage.input_tokens ?? 0) + (usage.cache_creation_input_tokens ?? 0) + (usage.cache_read_input_tokens ?? 0);
  return { native: frame.session_id, request: message.id, tokens };
}

export function addUsage(a, b) {
  if (a == null) return b;
  if (b == null) return a;
  const out = { ...a };
  for (const [key, value] of Object.entries(b)) {
    if (typeof value === "number") out[key] = (a[key] ?? 0) + value;
    else if (value && typeof value === "object" && !Array.isArray(value)) out[key] = addUsage(a[key], value);
    else if (!(key in out)) out[key] = value;
  }
  return out;
}
