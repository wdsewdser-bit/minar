import { spawn } from "node:child_process";
import crypto from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import tls from "node:tls";
import zlib from "node:zlib";
import {
  bindAbort,
  bindIdleTimeout,
  cachedUpstream,
  cliModel,
  freeLoopbackPort,
  GatewayError,
  isAgyAuthFailureStderr,
  merge,
  parseIdleTimeoutMs,
  relay,
  replaceRequest,
  requestPath,
  requireLocalProgram,
  resolveAccountGeminiDir,
  resolveDefaultAgyBin,
  upstreamEvents,
} from "./protocol.mjs";

const env = process.env,
  root = import.meta.dirname;
const managed = process.argv.includes("--harness-managed");
const state = path.resolve(env.AGY_GW_STATE ?? path.join(root, ".runtime"));
const accountsRoot = path.resolve(env.AGY_GW_ACCOUNTS_ROOT ?? path.join(os.homedir(), ".harness", "agy-accounts"));
fs.mkdirSync(state, { recursive: true });
const idleTimeoutMs = parseIdleTimeoutMs(env.AGY_GW_IDLE_TIMEOUT_MS);
const log = (id, route, detail) =>
  console.log(JSON.stringify({ time: new Date().toISOString(), id, route, ...detail }));
const HOST = "127.0.0.1";
// The keeper outlives hot deploys: one from 8c4c4eae or earlier names the forwarder port only AGY_GW_UPSTREAM_PORT.
const ports = [
  env.AGY_GW_PORT ?? 8790,
  env.AGY_GW_PROXY_PORT ?? 18877,
  env.AGY_GW_UPSTREAM_PORT ?? env.AGY_GW_FORWARD_PORT ?? 18878,
].map(Number);
if (
  ports.some((n) => !Number.isInteger(n) || n < 1024 || n > 65535 || [8766, 18766, 18767, 8787, 8788].includes(n)) ||
  new Set(ports).size !== 3
)
  throw Error("Invalid or reserved port configuration");
let [port, proxyPort, forwardPort] = ports;
let agy = resolveDefaultAgyBin(env);
let forwarded = env.AGY_GW_FORWARD_EXE ?? path.join(state, process.platform === "win32" ? "upstream.exe" : "upstream");
const key = fs.readFileSync(env.AGY_GW_TLS_KEY ?? path.join(state, "tls", "leaf.key"));
const cert = fs.readFileSync(env.AGY_GW_TLS_CERT ?? path.join(state, "tls", "leaf.crt"));
const hosts = new Set(["daily-cloudcode-pa.googleapis.com", "cloudcode-pa.googleapis.com"]);
const genPath = "/v1internal:streamGenerateContent";
const jobs = new Map(),
  children = new Set(),
  sockets = new Set();
const id = () => crypto.randomBytes(18).toString("hex");
const stopKey = id(),
  control = path.join(state, "control.json");
const plainEnv = { ...env };
for (const k of Object.keys(plainEnv)) if (/^(https?_proxy|all_proxy|no_proxy)$/i.test(k)) delete plainEnv[k];
if (process.platform === "win32") {
  // Signed out, agy opens a browser by itself through the rundll32 on PATH. No one asked for a
  // sign-in during a turn: it finds an empty one first.
  const shim = path.join(state, "no-browser"),
    key = Object.keys(plainEnv).find((k) => /^path$/i.test(k)) ?? "PATH";
  fs.mkdirSync(shim, { recursive: true });
  if (!fs.existsSync(path.join(shim, "rundll32.cmd"))) fs.writeFileSync(path.join(shim, "rundll32.cmd"), "");
  plainEnv[key] = shim + path.delimiter + (plainEnv[key] ?? "");
}
const MAX_BODY_BYTES = 64 * 1024 * 1024;
const agent = new http.Agent({ keepAlive: true, keepAliveMsecs: 15_000, maxSockets: 64 });
let stopping = false,
  shutdownTask;
function track(proc) {
  children.add(proc);
  proc.once("close", () => children.delete(proc));
  return proc;
}
function kill(proc) {
  if (!proc?.pid || proc.exitCode !== null || proc.signalCode !== null) return;
  if (process.platform !== "win32") {
    proc.kill("SIGKILL");
    return;
  }
  const killer = spawn("taskkill.exe", ["/PID", String(proc.pid), "/T", "/F"], { windowsHide: true, stdio: "ignore" });
  killer.on("error", () => proc.kill());
  killer.on("exit", (code) => {
    if (code !== 0 && proc.exitCode === null && proc.signalCode === null) proc.kill();
  });
}
function conn(sock) {
  sock.setNoDelay?.(true);
  sockets.add(sock);
  sock.once("close", () => sockets.delete(sock));
}
function send(res, status, obj, extraHeaders) {
  if (res.destroyed || res.writableEnded) return;
  if (!res.headersSent) res.writeHead(status, { "content-type": "application/json; charset=utf-8", ...extraHeaders });
  res.end(JSON.stringify(obj));
}
const errObj = (status, code, message) => ({
  error: {
    code: status,
    message,
    status:
      status === 400
        ? "INVALID_ARGUMENT"
        : status === 401
          ? "UNAUTHENTICATED"
          : status === 403
            ? "PERMISSION_DENIED"
            : status === 429
              ? "RESOURCE_EXHAUSTED"
              : status === 404
                ? "NOT_FOUND"
                : "UNAVAILABLE",
    details: [{ "@type": "type.googleapis.com/google.rpc.ErrorInfo", reason: code, domain: "harness.agy-gateway" }],
  },
});
function fail(job, status, code, message) {
  if (job.cancelled || job.res.destroyed) return;
  log(job.ref, "error", { code, status, model: job.model, detail: String(message ?? "").slice(0, 300) });
  const payload = errObj(status, code, message);
  if (job.res.headersSent) {
    job.res.end("data: " + JSON.stringify(payload) + "\n\n");
    return;
  }
  send(job.res, status, payload);
}
async function read(req, n = MAX_BODY_BYTES, onChunk) {
  const chunks = [];
  let count = 0;
  for await (const c of req) {
    onChunk?.(c);
    count += c.length;
    if (count > n) throw new GatewayError("REQUEST_TOO_LARGE", 400, "Request too large");
    chunks.push(c);
  }
  return Buffer.concat(chunks);
}
const proxyHeaders = (req, host) => {
  const h = { ...req.headers, "x-upstream-host": host };
  for (const k of ["connection", "proxy-authorization", "proxy-connection"]) delete h[k];
  return h;
};
const forward = (req, headers, cb) =>
  http.request({ hostname: HOST, port: forwardPort, path: req.url, method: req.method, headers, agent }, cb);
const mitm = http.createServer(async (req, res) => {
  const host = req.socket.servername || req.headers.host?.split(":")[0];
  const job = jobs.get(req.socket.jobToken);
  if (!hosts.has(host) || !job || job.cancelled || job.timedOut) {
    send(res, 403, {});
    return;
  }
  if (req.method !== "POST" || !req.url.startsWith(genPath)) {
    job.touch?.();
    const u = forward(req, proxyHeaders(req, host), (r) => {
      job.touch?.();
      relay(r, res);
    });
    res.on("close", () => u.destroy());
    u.on("error", () => send(res, 502, {}));
    req.pipe(u);
    return;
  }
  // agy may retry or try a follow-on generation. Only the first gets forwarded.
  const ack = () => {
    if (res.destroyed || res.writableEnded) return;
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.end(
      "data: " +
        JSON.stringify({
          response: {
            candidates: [{ content: { role: "model", parts: [{ text: "." }] }, finishReason: "STOP" }],
            usageMetadata: { promptTokenCount: 1, candidatesTokenCount: 1, totalTokenCount: 2 },
          },
        }) +
        "\n\n",
    );
  };
  if (job.used) {
    ack();
    return;
  }
  job.used = true;
  job.touch?.();
  try {
    let raw = await read(req, MAX_BODY_BYTES, () => job.touch?.());
    if (job.cancelled || job.timedOut) return;
    if (req.headers["content-encoding"] === "gzip") raw = zlib.gunzipSync(raw, { maxOutputLength: MAX_BODY_BYTES });
    const envelope = JSON.parse(raw);
    const out = Buffer.from(JSON.stringify(replaceRequest(envelope, job.body)));
    const headers = proxyHeaders(req, host);
    delete headers["content-encoding"];
    delete headers["transfer-encoding"];
    headers["content-length"] = String(out.length);
    const u = forward(req, headers, async (r) => {
      job.touch?.();
      const unzip = r.headers["content-encoding"] === "gzip" ? zlib.createGunzip() : null;
      if (unzip) {
        r.on("error", (e) => unzip.destroy(e));
        r.on("aborted", () => unzip.destroy(new Error("upstream aborted")));
      }
      const body = unzip ? r.pipe(unzip) : r;
      job.abort = () => {
        u.destroy();
        r.destroy();
        unzip?.destroy();
      };
      if (job.cancelled || job.timedOut) {
        job.abort();
        return;
      }
      try {
        if (r.statusCode !== 200) {
          const raw = await read(body, MAX_BODY_BYTES, () => job.touch?.());
          let obj;
          if (!r.complete || r.aborted) throw new Error("upstream error body truncated");
          try {
            obj = JSON.parse(raw);
          } catch {}
          const snippet = String(raw ?? "")
            .replace(/\s+/g, " ")
            .trim()
            .slice(0, 400);
          log(job.ref, "error", { status: r.statusCode, code: "UPSTREAM_REJECTED", model: job.model, body: snippet });
          const passthrough = {};
          if (r.headers["retry-after"]) passthrough["retry-after"] = String(r.headers["retry-after"]);
          if (r.headers["retry-after-ms"]) passthrough["retry-after-ms"] = String(r.headers["retry-after-ms"]);
          // Keep the upstream status and reason visible; a 429/401/403 stays accurate so the caller backs off or rotates.
          if (obj?.error) send(job.res, r.statusCode, obj, passthrough);
          else {
            const mappedStatus = [400, 401, 403, 404, 429].includes(r.statusCode) ? r.statusCode : 502;
            fail(
              job,
              mappedStatus,
              "UPSTREAM_REJECTED",
              "Gemini rejected the upstream request (upstream HTTP " +
                r.statusCode +
                (snippet ? ": " + snippet : "") +
                ")",
            );
          }
          return;
        }
        const merged = {};
        let seen = false;
        for await (const event of upstreamEvents(body, () => job.touch?.())) {
          job.touch?.();
          const payload = event.response ?? event;
          if (job.cancelled || job.timedOut) return;
          if (job.stream) {
            if (!job.res.headersSent)
              job.res.writeHead(200, {
                "content-type": "text/event-stream; charset=utf-8",
                "cache-control": "no-cache",
              });
            if (!job.res.write("data: " + JSON.stringify(payload) + "\n\n"))
              await new Promise((resolve) => {
                const done = () => {
                  job.res.off("drain", done);
                  job.res.off("close", done);
                  resolve();
                };
                job.res.once("drain", done);
                job.res.once("close", done);
              });
          } else merge(merged, payload);
          seen = true;
        }
        if (!r.complete || r.aborted) throw new Error("upstream SSE stream truncated");
        if (!job.cancelled && !job.timedOut) {
          if (!seen) fail(job, 502, "UPSTREAM_EMPTY", "Gemini returned no events");
          else if (job.stream) job.res.end();
          else send(job.res, 200, merged);
        }
      } catch (err) {
        if (!job.cancelled && !job.timedOut)
          fail(
            job,
            502,
            "UPSTREAM_STREAM_ERROR",
            "Could not read Gemini response" + (err?.message ? ": " + String(err.message).slice(0, 200) : ""),
          );
      } finally {
        ack();
      }
    });
    job.abort = () => u.destroy();
    u.on("error", (err) => {
      if (!job.cancelled && !job.timedOut)
        fail(
          job,
          502,
          "UPSTREAM_CONNECTION_ERROR",
          "Could not reach Gemini" + (err?.message ? ": " + String(err.message).slice(0, 200) : ""),
        );
      ack();
    });
    u.end(out);
    log(job.ref, "gateway", { model: job.model, stream: job.stream });
  } catch (err) {
    if (!job.cancelled && !job.timedOut)
      fail(
        job,
        502,
        "AGY_REQUEST_INVALID",
        "Could not read agy generation request" + (err?.message ? ": " + String(err.message).slice(0, 200) : ""),
      );
    ack();
  }
});
const proxy = http.createServer((_q, res) => send(res, 400, {}));
proxy.on("connection", conn);
proxy.on("connect", (req, sock, head) => {
  const jobToken = Buffer.from(String(req.headers["proxy-authorization"] ?? "").replace(/^Basic /i, ""), "base64")
    .toString()
    .split(":")[0];
  const job = jobs.get(jobToken);
  if (!job || job.cancelled || job.timedOut) {
    sock.end("HTTP/1.1 407 Proxy Authentication Required\r\n\r\n");
    return;
  }
  const [host, dest = "443"] = req.url.split(":");
  if (dest !== "443" || !host) {
    sock.end("HTTP/1.1 403 Forbidden\r\n\r\n");
    return;
  }
  sock.on("error", () => {});
  if (hosts.has(host)) {
    sock.write("HTTP/1.1 200 Connection Established\r\n\r\n");
    if (head.length) sock.unshift(head);
    const secured = new tls.TLSSocket(sock, { isServer: true, key, cert, ALPNProtocols: ["http/1.1"] });
    secured.jobToken = jobToken;
    secured.on("error", () => secured.destroy());
    mitm.emit("connection", secured);
    return;
  }
  const destSock = net.connect(443, host, () => {
    sock.write("HTTP/1.1 200 Connection Established\r\n\r\n");
    if (head.length) destSock.write(head);
    sock.pipe(destSock).pipe(sock);
  });
  conn(destSock);
  destSock.on("error", () => sock.destroy());
  sock.on("close", () => destSock.destroy());
});
const service = http.createServer(async (req, res) => {
  const ref = id();
  const job = { ref, res };
  // Everything runs inside the try: an error thrown outside it would end the process and every running turn.
  try {
    requireLocalProgram(req.headers);
    const pathname = requestPath(req.url);
    if (req.method === "GET" && pathname === "/health") {
      send(res, 200, { ok: !stopping, pid: process.pid });
      return;
    }
    if (
      !managed &&
      req.method === "POST" &&
      pathname === "/_shutdown" &&
      req.headers.authorization === "Bearer " + stopKey
    ) {
      send(res, 200, { ok: true });
      void shutdown();
      return;
    }
    const m = /^\/v1beta\/models\/([a-z0-9-]+):(generateContent|streamGenerateContent)$/.exec(pathname);
    if (!m || req.method !== "POST")
      throw new GatewayError("NOT_FOUND", 404, "Use the Gemini generateContent endpoint");
    if (stopping) throw new GatewayError("GATEWAY_STOPPING", 503, "Gateway is stopping");
    let body;
    try {
      body = JSON.parse(await read(req));
    } catch (e) {
      throw e instanceof GatewayError ? e : new GatewayError("INVALID_JSON", 400, "Expected JSON request");
    }
    replaceRequest({}, body);
    if (stopping || res.destroyed) {
      if (res.destroyed) return;
      throw new GatewayError("GATEWAY_STOPPING", 503, "Gateway is stopping");
    }
    const model = cliModel(m[1], body.generationConfig);
    const rawSlot = Array.isArray(req.headers["x-harness-agy-account"])
      ? req.headers["x-harness-agy-account"][0]
      : req.headers["x-harness-agy-account"];
    const accountDir = resolveAccountGeminiDir(accountsRoot, rawSlot);
    const accountSlot = accountDir ? String(rawSlot).trim() : null;
    Object.assign(job, { model, body, stream: m[2] === "streamGenerateContent", accountSlot });
    jobs.set(ref, job);
    bindAbort(res, job, kill);
    const idle = bindIdleTimeout(res, job, idleTimeoutMs, () => {
      job.timedOut = true;
      try {
        job.abort?.();
      } finally {
        if (job.child) kill(job.child);
      }
      fail(job, 504, "AGY_TIMEOUT", "No completed Gemini response before idle deadline");
    });
    job.touch = idle.reset;
    let killTimer = null;
    const clearKillTimer = () => {
      if (killTimer !== null) {
        clearTimeout(killTimer);
        killTimer = null;
      }
    };
    res.once("close", () => {
      idle.clear();
      jobs.delete(ref);
      if (job.cancelled && !job.timedOut)
        log(ref, "error", { code: "CLIENT_DISCONNECTED", model, account: accountSlot });
    });
    res.once("finish", () => {
      idle.clear();
      killTimer = setTimeout(() => kill(job.child), 5000);
      killTimer.unref?.();
    });
    const proxyUrl = "http://" + ref + ":x@" + HOST + ":" + proxyPort;
    const agyArgs = accountDir
      ? [
          "--gemini_dir=" + accountDir,
          "--print=HARNESS-GATEWAY-" + ref,
          "--model",
          model,
          "--output-format",
          "stream-json",
        ]
      : ["--print=HARNESS-GATEWAY-" + ref, "--model", model, "--output-format", "stream-json"];
    const childEnv = {
      ...plainEnv,
      ...(accountDir ? { AGY_CLI_FORCE_FILE_TOKEN_STORAGE: "1" } : {}),
      HTTPS_PROXY: proxyUrl,
      HTTP_PROXY: proxyUrl,
      NO_PROXY: "127.0.0.1,localhost,::1",
    };
    const child = track(
      spawn(agy, agyArgs, {
        cwd: state,
        env: childEnv,
        windowsHide: true,
        stdio: ["ignore", "ignore", "pipe"],
      }),
    );
    job.child = child;
    let stderrBuf = "";
    child.stderr?.on("data", (chunk) => {
      if (stderrBuf.length < 4096) stderrBuf += chunk.toString("utf8").slice(0, 4096 - stderrBuf.length);
      if (!job.used && !job.authFailed && !job.cancelled && !job.timedOut && isAgyAuthFailureStderr(stderrBuf)) {
        job.authFailed = true;
        kill(child);
        fail(job, 401, "AGY_AUTH_REQUIRED", "AGY account authentication required; please re-login");
      }
    });
    child.once("spawn", () => log(ref, "gateway", { event: "agy_spawn", pid: child.pid, model, account: accountSlot }));
    child.once("error", (err) => {
      clearKillTimer();
      if (!job.cancelled && !job.timedOut)
        fail(
          job,
          502,
          "AGY_SPAWN_FAILED",
          "Could not start agy" + (err?.message ? ": " + String(err.message).slice(0, 200) : ""),
        );
    });
    child.once("close", (code, signal) => {
      clearKillTimer();
      const stderrTail = stderrBuf.replace(/\s+/g, " ").trim().slice(-240);
      log(ref, job.cancelled ? "error" : "gateway", {
        event: "agy_exit",
        pid: child.pid,
        code,
        signal,
        model,
        account: accountSlot,
        ...(!job.used && stderrTail ? { stderr: stderrTail } : {}),
      });
      if (!job.used && !job.authFailed && !job.cancelled && !job.timedOut && !res.writableEnded) {
        const reason = stderrTail
          ? ": " + stderrTail
          : code !== null
            ? " (exit " + code + ")"
            : signal
              ? " (signal " + signal + ")"
              : "";
        fail(job, 502, "AGY_NO_REQUEST", "agy exited before sending a generation request" + reason);
      }
    });
  } catch (e) {
    fail(job, e.status ?? 500, e.code ?? "INTERNAL", e instanceof GatewayError ? e.message : "Gateway request failed");
  }
});
// Exceed reqwest's 30s pool_idle_timeout so client always closes idle keep-alive sockets first.
service.keepAliveTimeout = 65_000;
service.headersTimeout = 70_000;
service.requestTimeout = 0;
service.on("connection", conn);

function shutdown() {
  if (shutdownTask) return shutdownTask;
  stopping = true;
  if (managed) process.stdin.destroy();
  service.close();
  proxy.close();
  agent.destroy();
  for (const job of jobs.values()) {
    job.abort?.();
    kill(job.child);
  }
  for (const sock of sockets) sock.destroy();
  const pending = [...children].map((proc) => {
    const closed = once(proc, "close").catch(() => {});
    kill(proc);
    return closed;
  });
  shutdownTask = (async () => {
    await Promise.race([Promise.allSettled(pending), new Promise((ok) => setTimeout(ok, 4500).unref())]);
    if (!managed) {
      try {
        if (JSON.parse(fs.readFileSync(control, "utf8")).token === stopKey) fs.unlinkSync(control);
      } catch {}
    }
  })();
  return shutdownTask;
}

function requireExe(name, setting) {
  const hasPath = path.isAbsolute(name) || /[\\/]/.test(name);
  const dirs = hasPath ? [state] : (env.PATH ?? "").split(path.delimiter).filter(Boolean);
  const names = process.platform === "win32" && !path.extname(name) ? [name, name + ".exe"] : [name];
  for (const dir of dirs) {
    for (const candidate of names) {
      const file = path.resolve(dir, candidate);
      if (fs.statSync(file, { throwIfNoEntry: false })?.isFile()) return file;
    }
  }
  throw Error(setting + " executable not found: " + name);
}

const upstreamDir = path.join(root, "upstream");
async function buildUpstream(out) {
  const go = track(
    spawn("go", ["build", "-o", out, "."], {
      cwd: upstreamDir,
      env: { ...env, GOTOOLCHAIN: "local" },
      windowsHide: true,
      stdio: ["ignore", "inherit", "inherit"],
    }),
  );
  const [code, signal] = await once(go, "close").catch((e) => {
    throw Error("Could not execute Go (go on PATH): " + e.message);
  });
  if (code !== 0) throw Error("Go forwarder build failed (" + (signal ?? code) + ")");
}
const listen = (s, n) =>
  new Promise((ok, no) => {
    s.once("error", no);
    s.listen(n, HOST, ok);
  });
const open = () =>
  new Promise((resolve) => {
    const c = net.connect(forwardPort, HOST);
    c.setTimeout(200);
    c.once("timeout", () => {
      c.destroy();
      resolve(false);
    });
    c.once("error", () => resolve(false));
    c.once("connect", () => {
      c.destroy();
      resolve(true);
    });
  });
for (const sig of ["SIGINT", "SIGTERM"]) process.on(sig, () => void shutdown());
try {
  if (managed) {
    // The parent holds this pipe; EOF only shuts down this instance. No shared control
    // file is created, so a force-killed managed instance doesn't block future starts.
    process.stdin.once("end", () => void shutdown());
    process.stdin.once("error", () => void shutdown());
    process.stdin.resume();
    agy = requireExe(agy, "AGY_GW_BIN");
    forwarded = env.AGY_GW_FORWARD_EXE
      ? requireExe(forwarded, "AGY_GW_FORWARD_EXE")
      : await cachedUpstream(state, upstreamDir, buildUpstream);
  } else {
    // Exclusive state prevents two manual starters from replacing each other's control token.
    fs.writeFileSync(control, JSON.stringify({ pid: process.pid, port, token: stopKey }), { flag: "wx", mode: 0o600 });
  }
  if (managed) {
    // Only this process uses these two ports, so a managed instance moves off a taken one instead of
    // failing the turn that waits for it. A manual start keeps the explicit error below.
    if (await open()) forwardPort = 0;
    forwardPort = await freeLoopbackPort(forwardPort, [port, proxyPort]);
    proxyPort = await freeLoopbackPort(proxyPort, [port, forwardPort]);
  }
  if (await open()) throw Error("Go forwarder port already in use: " + forwardPort);
  if (!stopping) {
    const go = track(
      spawn(forwarded, ["-listen", HOST + ":" + forwardPort], {
        cwd: state,
        env: plainEnv,
        stdio: ["ignore", "ignore", "inherit"],
        windowsHide: true,
      }),
    );
    go.once("error", (e) => {
      console.error("Could not start Go forwarder: " + e.message);
      void shutdown();
    });
    go.once("exit", (code, signal) => {
      if (!stopping) {
        console.error("Go forwarder exited: " + (signal ?? code));
        void shutdown();
      }
    });
    for (let i = 0; !(await open()); i++) {
      if (i >= 49 || stopping) throw Error("Forwarder did not start");
      await new Promise((ok) => setTimeout(ok, 100));
    }
    if (!stopping) await listen(proxy, proxyPort);
    if (!stopping) await listen(service, port);
  }
  log("startup", "gateway", { port, proxyPort, forwardPort });
} catch (e) {
  console.error(e.message);
  process.exitCode = 1;
  await shutdown();
}
