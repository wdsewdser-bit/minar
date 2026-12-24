import crypto from "node:crypto";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { pipeline } from "node:stream";

export class GatewayError extends Error {
  constructor(code, status, message) {
    super(message);
    Object.assign(this, { code, status });
  }
}
/**
 * Refuses requests made by web pages. Any page can send requests to a loopback port: a browser then names the
 * page in Origin, and a page that lets its own domain resolve to 127.0.0.1 still sends that domain as Host.
 * The port in Host is not compared, a port forward may change it.
 */
export function requireLocalProgram(headers) {
  const host = (headers.host ?? "").replace(/:\d*$/, "").toLowerCase();
  if (headers.origin !== undefined || (host !== "127.0.0.1" && host !== "localhost"))
    throw new GatewayError("FORBIDDEN_CLIENT", 403, "Only programs on this computer can use the gateway");
}
/** The path of a request target; the target may also be an absolute URL (sent through a proxy). */
export function requestPath(target) {
  const url = URL.parse(target, "http://gateway.local");
  if (!url) throw new GatewayError("INVALID_REQUEST", 400, "Malformed request URL");
  return url.pathname;
}
export const clean = (x) =>
  Array.isArray(x)
    ? x.map(clean)
    : x !== null && typeof x === "object"
      ? Object.fromEntries(
          Object.entries(x)
            .filter(([key]) => key !== "$schema")
            .map(([key, v]) => [key, clean(v)]),
        )
      : x;

const fields = [
  "contents",
  "tools",
  "toolConfig",
  "systemInstruction",
  "generationConfig",
  "safetySettings",
  "cachedContent",
  "labels",
];
export function replaceRequest(envelope, body) {
  if (!Array.isArray(body?.contents)) throw new GatewayError("INVALID_CONTENTS", 400, "contents must be an array");
  const payload = Object.fromEntries(fields.filter((k) => Object.hasOwn(body, k)).map((k) => [k, body[k]]));
  // Preserve user data (including function args/results); clean only tool schemas.
  if (Object.hasOwn(payload, "tools")) payload.tools = clean(payload.tools);
  const req = { ...envelope.request };
  for (const k of fields) delete req[k];
  return { ...envelope, request: { ...req, ...payload } };
}
export function cliModel(model, config) {
  // agy models lists gemini-4-<family>-<effort> and the newer unprefixed gemini-helium-<effort>.
  const m = /^gemini-(4-(?:hydrogen|carbon|neon|argon)|helium)(?:-(low|medium|high|xhigh))?$/.exec(model);
  if (!m) throw new GatewayError("UNSUPPORTED_MODEL", 400, "Use a Gemini model from agy models");
  const level =
    m[2] ??
    { MINIMAL: "low", LOW: "low", MEDIUM: "medium", HIGH: "high" }[config?.thinkingConfig?.thinkingLevel] ??
    "medium";
  return "gemini-" + m[1] + "-" + level;
}
export async function* upstreamEvents(res, onChunk) {
  let buffer = "",
    data = [];
  for await (const text of res.setEncoding("utf8")) {
    onChunk?.(text);
    buffer += text;
    let i;
    while ((i = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, i).replace(/\r$/, "");
      buffer = buffer.slice(i + 1);
      if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
      if (!line && data.length) {
        const s = data.join("\n");
        data = [];
        if (s !== "[DONE]") yield JSON.parse(s);
      }
    }
  }
  if (buffer.startsWith("data:")) data.push(buffer.slice(5).trimStart());
  if (data.length && data.join("\n") !== "[DONE]") yield JSON.parse(data.join("\n"));
}
export function merge(out, event) {
  const { candidates, usageMetadata, ...rest } = event;
  Object.assign(out, rest);
  if (usageMetadata) out.usageMetadata = usageMetadata;
  if (!candidates) return;
  out.candidates ??= [];
  for (const [i, c] of candidates.entries()) {
    const index = c.index ?? i;
    const n = out.candidates.findIndex((x) => x.index === index);
    const previous = n === -1 ? undefined : out.candidates[n];
    const next = { ...previous, ...c, index };
    if (c.content) {
      const parts = previous?.content?.parts ?? [];
      for (const part of c.content.parts ?? []) parts.push(part);
      next.content = { ...previous?.content, ...c.content, parts };
    }
    if (n === -1) out.candidates.push(next);
    else out.candidates[n] = next;
  }
}
// Unlike pipe(), an upstream that breaks off mid-body also resets the client, which would
// otherwise wait for the rest until the job's idle timeout.
export function relay(upstream, res) {
  res.writeHead(upstream.statusCode, upstream.headers);
  pipeline(upstream, res, () => {});
}

export function bindAbort(response, job, kill) {
  response.once("close", () => {
    if (response.writableFinished || job.cancelled || job.timedOut) return;
    job.cancelled = true;
    // Kill even if tearing down the upstream stream throws.
    try {
      job.abort?.();
    } finally {
      if (job.child) kill(job.child);
    }
  });
}

export const DEFAULT_IDLE_TIMEOUT_MS = 315_000;

export function parseIdleTimeoutMs(raw, fallback = DEFAULT_IDLE_TIMEOUT_MS) {
  if (raw === undefined || raw === null || raw === "") return fallback;
  const n = Number(raw);
  return Number.isFinite(n) && n > 0 ? Math.floor(n) : fallback;
}

export function bindIdleTimeout(response, job, ms, onTimeout) {
  const delayMs = parseIdleTimeoutMs(ms, DEFAULT_IDLE_TIMEOUT_MS);
  let timer = null;
  let stopped = false;
  const clear = () => {
    stopped = true;
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  };
  const reset = () => {
    if (stopped || job.cancelled || job.timedOut || response.destroyed || response.writableFinished) return;
    if (timer !== null) clearTimeout(timer);
    timer = setTimeout(() => {
      timer = null;
      if (stopped || job.cancelled || job.timedOut || response.destroyed || response.writableFinished) return;
      stopped = true;
      onTimeout();
    }, delayMs);
    timer.unref?.();
  };
  response.once("close", clear);
  response.once("finish", clear);
  reset();
  return { reset, clear };
}

export function isCachedBinaryFresh(binaryPath, sourcePaths, statSync = fs.statSync) {
  const binStat = statSync(binaryPath, { throwIfNoEntry: false });
  if (!binStat?.isFile() || binStat.size === 0) return false;
  for (const src of sourcePaths) {
    const srcStat = statSync(src, { throwIfNoEntry: false });
    if (srcStat && binStat.mtimeMs <= srcStat.mtimeMs) return false;
  }
  return true;
}

// The Go forwarder in `state`, named after its sources: releases with the same sources share one
// build, and a new one never has to replace the file a running gateway holds open.
export async function cachedUpstream(state, sourceDir, build, ext = process.platform === "win32" ? ".exe" : "") {
  let sources = [];
  try {
    sources = fs
      .readdirSync(sourceDir)
      .filter((name) => /\.go$|^go\.(mod|sum)$/.test(name) && !name.endsWith("_test.go"))
      .sort();
  } catch {}
  const hash = crypto.createHash("sha256");
  for (const name of sources) {
    const content = fs.readFileSync(path.join(sourceDir, name));
    hash.update(`${name}\0${content.length}\0`).update(content);
  }
  const cached = path.join(state, `upstream-${hash.digest("hex")}${ext}`);
  const built = () => fs.statSync(cached, { throwIfNoEntry: false })?.size > 0;
  if (built()) return cached;
  const tmp = path.join(state, `upstream-${crypto.randomUUID()}.tmp${ext}`);
  const discard = () => {
    try {
      fs.rmSync(tmp, { force: true });
    } catch {}
  };
  try {
    await build(tmp);
  } catch (e) {
    discard();
    // Earlier versions left an unhashed binary here; it is the only one a machine without Go has.
    const legacy = path.join(state, "upstream" + ext);
    if (
      isCachedBinaryFresh(
        legacy,
        sources.map((name) => path.join(sourceDir, name)),
      )
    )
      return legacy;
    throw e;
  }
  try {
    // Flushed before it gets its final name: nothing rebuilds a file that a power cut left broken there.
    const file = fs.openSync(tmp, "r+");
    try {
      fs.fsyncSync(file);
    } finally {
      fs.closeSync(file);
    }
    if (!built()) fs.renameSync(tmp, cached);
  } catch {}
  if (!built()) {
    process.once("exit", discard);
    return tmp;
  }
  discard();
  return cached;
}

export function resolveDefaultAgyBin(env = process.env, platform = process.platform) {
  const explicit = env?.AGY_GW_BIN?.trim();
  if (explicit) return explicit;
  if (platform === "win32" && env?.LOCALAPPDATA) {
    const la = env.LOCALAPPDATA;
    const direct = path.join(la, "agy", "bin", "agy.exe");
    const candidates = [direct];
    try {
      for (const entry of fs.readdirSync(path.join(la, "Packages"))) {
        candidates.push(path.join(la, "Packages", entry, "LocalCache", "Local", "agy", "bin", "agy.exe"));
      }
    } catch {}
    let best = null;
    let bestMtime = -Infinity;
    for (const candidate of candidates) {
      try {
        const st = fs.statSync(candidate);
        if (st.isFile() && st.mtimeMs > bestMtime) {
          bestMtime = st.mtimeMs;
          best = candidate;
        }
      } catch {}
    }
    return best ?? direct;
  }
  return "agy";
}

const ACCOUNT_SLOT_RE = /^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$/;

export function resolveAccountGeminiDir(accountsRoot, rawSlot, statSync = fs.statSync) {
  if (rawSlot === undefined || rawSlot === null) return null;
  const slot = String(rawSlot).trim();
  if (!slot) return null;
  if (!ACCOUNT_SLOT_RE.test(slot)) {
    throw new GatewayError("INVALID_ACCOUNT", 400, "Invalid AGY account slot");
  }
  const root = path.resolve(accountsRoot);
  const dir = path.resolve(root, slot);
  const rel = path.relative(root, dir);
  if (!rel || rel !== slot || rel.startsWith("..") || path.isAbsolute(rel)) {
    throw new GatewayError("INVALID_ACCOUNT", 400, "Invalid AGY account path");
  }
  if (!statSync(dir, { throwIfNoEntry: false })?.isDirectory()) {
    throw new GatewayError("ACCOUNT_NOT_FOUND", 404, "AGY account directory not found");
  }
  return dir;
}

// `wanted` if loopback can bind it, otherwise a port the OS picks outside `avoid`.
export async function freeLoopbackPort(wanted, avoid = []) {
  for (const candidate of [wanted, 0, 0, 0, 0]) {
    const got = await new Promise((resolve) => {
      const probe = net.createServer().once("error", () => resolve(null));
      probe.listen(candidate, "127.0.0.1", () => {
        const { port } = probe.address();
        probe.close(() => resolve(port));
      });
    });
    if (got !== null && !avoid.includes(got)) return got;
  }
  throw Error("No free loopback port");
}

export function isAgyAuthFailureStderr(text) {
  return /Authentication required|Not signed in|invalid_grant|UNAUTHENTICATED/i.test(String(text ?? ""));
}
