// Claude 订阅桥接主进程：stdio 私有 JSON 行协议、唯一 stdin 读取器、非阻塞分发、stdout 排空后退出。
// Claude bridge main process: stdio JSON-line protocol, single stdin reader, non-blocking dispatch, stdout drain before exit.
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { ClaudeBridgeSession } from "./session.mjs";
import { sweepTokenFiles } from "./temp-files.mjs";

const protocol = JSON.parse(readFileSync(new URL("./protocol.json", import.meta.url), "utf8"));
export const PROTOCOL_VERSION = protocol.version;

export function createBridgeServer({
  stdin = process.stdin,
  stdout = process.stdout,
  stderr = process.stderr,
  sessionOptions = {},
  onShutdown = null,
  flushTimeoutMs = 5000,
} = {}) {
  const inFlightWrites = new Set();
  const writeWaiters = new Set();

  const writeLine = (obj) => {
    if (stdout.writableEnded || stdout.destroyed) return Promise.resolve();
    const frame = JSON.stringify(obj) + "\n";

    const p = new Promise((resolve) => {
      let cbDone = false;
      let drainDone = false;
      const finish = () => {
        if (cbDone && drainDone) resolve();
      };
      const onError = () => {
        cbDone = true;
        drainDone = true;
        resolve();
      };

      let ok = true;
      try {
        ok = stdout.write(frame, () => {
          cbDone = true;
          stdout.off?.("error", onError);
          finish();
        });
      } catch {
        onError();
        return;
      }

      if (ok) {
        drainDone = true;
        finish();
      } else {
        stdout.once?.("error", onError);
        stdout.once?.("drain", () => {
          drainDone = true;
          stdout.off?.("error", onError);
          finish();
        });
      }
    });

    inFlightWrites.add(p);
    for (const notify of writeWaiters) notify();
    p.finally(() => inFlightWrites.delete(p));
    return p;
  };

  async function flushStdout(timeoutMs = flushTimeoutMs) {
    const deadline = Date.now() + timeoutMs;
    while (inFlightWrites.size > 0) {
      let timer;
      let done;
      try {
        done = await Promise.race([
          Promise.allSettled([...inFlightWrites]).then(() => true),
          new Promise((resolve) => {
            timer = setTimeout(() => resolve(false), Math.max(0, deadline - Date.now()));
          }),
        ]);
      } finally {
        clearTimeout(timer);
      }
      if (!done) {
        const err = new Error("stdout flush timed out; output may be truncated");
        err.code = "STDOUT_FLUSH_TIMEOUT";
        stderr.write("[claude-bridge] STDOUT_FLUSH_TIMEOUT: " + err.message + "\n");
        throw err;
      }
    }
  }

  const session = new ClaudeBridgeSession({
    ...sessionOptions,
    emitEvent: (ev) => {
      void writeLine(ev);
    },
  });

  const sendResponse = (id, result) => writeLine({ type: "response", id, ok: true, result });

  const sendError = (id, err) =>
    writeLine({
      type: "response",
      id,
      ok: false,
      error: {
        code: err?.code || "INTERNAL_ERROR",
        message: err?.message || String(err),
        details: err?.details || (err?.from ? { from: err.from, to: err.to } : {}),
      },
    });

  const inFlight = new Set();
  const trackDispatch = (req) => {
    const p = dispatch(req);
    inFlight.add(p);
    p.finally(() => inFlight.delete(p));
    return p;
  };

  async function waitForInFlight() {
    while (inFlight.size > 0) {
      // Dispatches can await stdout callbacks. Wake on newly queued writes so EOF
      // also enforces the flush deadline when a response is produced later.
      let notify;
      const writeQueued = new Promise((resolve) => {
        notify = resolve;
      });
      writeWaiters.add(notify);
      try {
        if (inFlightWrites.size > 0) await flushStdout();
        else await Promise.race([Promise.allSettled([...inFlight]), writeQueued]);
      } finally {
        writeWaiters.delete(notify);
      }
    }
  }

  async function dispatch(req) {
    const id = req?.id ?? null;
    const op = req?.op;
    const params = req?.params || {};
    if (!op || typeof op !== "string") {
      await sendError(id, { code: "INVALID_REQUEST", message: 'Missing string "op" field' });
      return;
    }

    try {
      if (req.protocol_version !== undefined && req.protocol_version !== PROTOCOL_VERSION) {
        await sendError(id, { code: "PROTOCOL_MISMATCH", message: "Expected bridge protocol " + PROTOCOL_VERSION });
        return;
      }
      switch (op) {
        case "ping":
          await sendResponse(id, {
            pong: true,
            protocol_version: PROTOCOL_VERSION,
            state: session.state,
            ts: Date.now(),
          });
          break;

        case "initialize":
        case "start": {
          const res = await session.initialize(params);
          await sendResponse(id, { protocol_version: PROTOCOL_VERSION, ...res });
          break;
        }

        case "hot_arm":
          await sendResponse(id, session.hotArm(params));
          break;
        case "hot_park_stream":
          await sendResponse(id, session.hotParkStream(params));
          break;
        case "hot_park_wait":
          await sendResponse(id, session.hotParkWait(params));
          break;
        case "hot_fence": {
          await session.hotFreeze(params);
          // Enqueue the final control response *before* the ordered marker.
          // This is only a stream fence; persistence is acknowledged by the brain.
          const response = sendResponse(id, { fenced: true });
          session.emit("hot_fence", { deploy_id: params.deploy_id });
          await response;
          break;
        }
        case "hot_release":
        case "hot_terminate":
          await sendResponse(id, session.hotRelease(params, op === "hot_terminate"));
          break;

        case "usage":
          await sendResponse(
            id,
            await (params.fresh === true ? session.sampleUsage(params.run_id) : session.queryUsageFrame()),
          );
          break;
        case "status":
        case "capabilities":
          await sendResponse(id, session.getStatus());
          break;

        case "cache_baseline":
          await sendResponse(id, await session.cacheBaseline(params));
          break;
        case "restore_cache_baseline":
          await sendResponse(id, await session.restoreCacheBaseline(params));
          break;
        case "cache_keepalive": {
          await sendResponse(id, await session.cacheKeepalive(params));
          break;
        }

        case "send_turn":
        case "rewind": {
          const turnHandle = await session.sendTurn(op === "rewind" ? { ...params, use_safe_anchor: true } : params);
          turnHandle.completion.catch(() => {});
          await sendResponse(id, {
            accepted: turnHandle.accepted,
            turn_id: turnHandle.turn_id,
            transport: turnHandle.transport,
            rewind_used: turnHandle.rewind_used,
          });
          break;
        }

        case "steer": {
          const res = await session.steer(params.content ?? "");
          await sendResponse(id, res);
          break;
        }

        case "interrupt": {
          const res = await session.interrupt(params.reason || "rpc_interrupt");
          await sendResponse(id, {
            interrupted: res.interrupted,
            transport: res.transport,
            ...(res.receipt !== undefined ? { receipt: res.receipt } : {}),
            ...(res.request_id ? { request_id: res.request_id } : {}),
          });
          break;
        }

        case "strip_tail": {
          const res = await session.stripTail(params);
          await sendResponse(id, res);
          break;
        }

        case "shutdown":
        case "stop": {
          let exitCode = 0;
          try {
            const res = await session.stop(params.reason || "rpc_shutdown");
            void sendResponse(id, res);
            try {
              await flushStdout();
            } catch {
              exitCode = 1;
            }
          } catch (err) {
            exitCode = 1;
            try {
              await sendError(id, err);
              await flushStdout();
            } catch {
              /* ignore best-effort flush error */
            }
          } finally {
            cleanup();
            if (onShutdown) onShutdown(exitCode);
          }
          break;
        }

        default:
          await sendError(id, { code: "UNKNOWN_OP", message: `Unknown op: ${op}` });
      }
    } catch (err) {
      await sendError(id, err);
    }
  }

  let buffer = "";
  let closed = false;

  const onData = (chunk) => {
    buffer += typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
    let nl;
    while ((nl = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, nl).trim();
      buffer = buffer.slice(nl + 1);
      if (!line) continue;
      let parsed;
      try {
        parsed = JSON.parse(line);
      } catch (err) {
        void sendError(null, { code: "INVALID_JSON", message: `Malformed JSON request: ${err.message}` });
        continue;
      }
      void trackDispatch(parsed);
    }
  };

  const onEnd = () => {
    if (buffer.trim()) {
      const rest = buffer.trim();
      buffer = "";
      try {
        void trackDispatch(JSON.parse(rest));
      } catch (err) {
        void sendError(null, { code: "INVALID_JSON", message: `Malformed trailing JSON request: ${err.message}` });
      }
    }
  };

  const onError = (err) => {
    session.endHotGate("stdin_error");
    if (!stderr.writableEnded && !stderr.destroyed) {
      stderr.write(`[claude-bridge] stdin error: ${err?.message || err}\n`);
    }
  };

  const cleanup = () => {
    if (closed) return;
    closed = true;
    stdin.off("data", onData);
    stdin.off("end", onEnd);
    stdin.off("error", onError);
  };

  stdin.setEncoding?.("utf8");
  stdin.on("data", onData);
  stdin.on("end", onEnd);
  stdin.on("error", onError);

  return { session, cleanup, writeLine, waitForInFlight, flushStdout };
}

// Shared executable exit path, injectable for offline timeout regression tests.
export async function finishBridgeOnEof(server, { exit = (code) => process.exit(code), stderr = process.stderr } = {}) {
  let exitCode = 0;
  try {
    // A keeper EOF is terminal (unlike a brain detaching from the keeper).
    // Unblock callbacks before waiting on any dispatch that might depend on them.
    server.session.endHotGate("stdin_eof");
    // Drain already queued writes first: an in-flight dispatch can itself be awaiting a stuck write.
    await server.flushStdout();
    await server.waitForInFlight();
    await server.session.stop("stdin_eof");
    await server.flushStdout();
  } catch (err) {
    exitCode = 1;
    if (err.code !== "STDOUT_FLUSH_TIMEOUT") stderr.write("[claude-bridge] shutdown failed: " + err.message + "\n");
  }
  server.cleanup();
  exit(exitCode);
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
if (isMain) {
  // Read beside the loaded script, not from the workspace cwd or keeper's
  // release: the keeper itself can predate the code it is now spawning.
  const release = new URL("../../deploy-release.json", import.meta.url);
  let commit;
  try {
    commit = JSON.parse(readFileSync(release, "utf8")).commit;
  } catch {
    /* checkout, not a staged release */
  }
  if (typeof commit === "string") {
    process.stderr.write(
      `[claude-bridge] started pid=${process.pid} release=${commit} script=${fileURLToPath(import.meta.url)}\n`,
    );
  }
  let exitScheduled = false;
  const server = createBridgeServer({
    onShutdown: (exitCode) => {
      if (!exitScheduled) {
        exitScheduled = true;
        process.exit(exitCode);
      }
    },
  });

  // 服务端拉起时才有这个变量，跑测试或手动启动不清理 / Only the Harness host sets this, so tests and manual runs never sweep.
  if (process.env.HARNESS_CLAUDE_CHANNEL) {
    void sweepTokenFiles().then(({ length }) => {
      if (length) process.stderr.write(`[claude-bridge] removed ${length} stale token file(s)\n`);
    });
  }

  process.stdin.on("end", () => {
    if (exitScheduled) return;
    exitScheduled = true;
    void finishBridgeOnEof(server);
  });
}
