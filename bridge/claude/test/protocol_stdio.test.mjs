// 私有 stdio 协议、UTF-8 跨 chunk 解码、interrupt 跟踪、stdin EOF 排空与 probe.mjs 无副作用测试。
// Private stdio protocol, UTF-8 split-chunk decoding, interrupt pending tracking, stdin EOF drain, & probe.mjs zero-side-effect tests.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PassThrough, Writable } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createBridgeServer } from "../main.mjs";
import { ClaudeBridgeSession, SessionState } from "../session.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SANITIZED_DIR = path.resolve(HERE, "..", "fixtures", "sanitized");

function loadFixture(name) {
  return fs
    .readFileSync(path.join(SANITIZED_DIR, name), "utf8")
    .split(/\r?\n/)
    .filter(Boolean)
    .map((l) => JSON.parse(l));
}

function attachLineCollector(stream) {
  const messages = [];
  const waiters = [];
  let buf = "";
  stream.setEncoding?.("utf8");
  stream.on("data", (chunk) => {
    buf += String(chunk);
    let nl;
    while ((nl = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      const obj = JSON.parse(line);
      messages.push(obj);
      for (let i = waiters.length - 1; i >= 0; i--) {
        if (waiters[i].pred(obj)) {
          const w = waiters.splice(i, 1)[0];
          w.resolve(obj);
        }
      }
    }
  });
  return {
    messages,
    waitFor(pred, timeoutMs = 3000) {
      const existing = messages.find(pred);
      if (existing) return Promise.resolve(existing);
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          reject(new Error(`Timed out waiting for protocol frame (${messages.length} received)`));
        }, timeoutMs);
        waiters.push({
          pred,
          resolve: (obj) => {
            clearTimeout(timer);
            resolve(obj);
          },
        });
      });
    },
  };
}

test("protocol_single_reader_nonblocking_steer_and_interrupt_during_gate", async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const collector = attachLineCollector(stdout);

  const gateSteerFixture = loadFixture("08-gate-steer.jsonl");
  const capturedSteerTexts = [];
  let interrupted = false;

  const server = createBridgeServer({
    stdin,
    stdout,
    stderr,
    sessionOptions: {
      cwd: HERE,
      selfCheckFn: async () => ({
        checked_at: Date.now(),
        sdk: { available: true, version: "0.3.325", resume_session_at_supported: true, error: null },
        cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
        rewind_available: true,
        preferred_transport: "sdk",
        can_tail_strip_thinking: true,
        warnings: [],
      }),
      sdkQuery: ({ prompt }) => {
        const readLoop = (async () => {
          for await (const msg of prompt) {
            if (msg?.message?.content && msg.message.content !== "Run gate tool") {
              capturedSteerTexts.push(msg.message.content);
            }
          }
        })();

        let notifyAbort;
        const abortPromise = new Promise((r) => {
          notifyAbort = r;
        });

        const gen = (async function* () {
          yield gateSteerFixture[0];
          yield gateSteerFixture[1];
          await abortPromise;
          yield gateSteerFixture[3];
          yield gateSteerFixture[9];
          await readLoop;
        })();

        gen.interrupt = async () => {
          interrupted = true;
          notifyAbort();
          return { still_queued: [] };
        };
        gen.close = () => {
          notifyAbort();
        };
        return gen;
      },
    },
  });

  const send = (obj) => stdin.write(JSON.stringify(obj) + "\n");

  const contract = JSON.parse(fs.readFileSync(new URL("../protocol.json", import.meta.url), "utf8"));
  send({ id: "bad-version", op: "initialize", protocol_version: "invalid", params: {} });
  const refused = await collector.waitFor((m) => m.id === "bad-version");
  assert.equal(refused.error.code, "PROTOCOL_MISMATCH");
  send({ id: "init-1", op: "initialize", protocol_version: contract.version, params: {} });
  const initResp = await collector.waitFor((m) => m.type === "response" && m.id === "init-1");
  assert.equal(initResp.result.protocol_version, contract.version);
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, "Idle");

  stdin.write("{not-valid-json\n");
  const badResp = await collector.waitFor(
    (m) => m.type === "response" && m.ok === false && m.error.code === "INVALID_JSON",
  );
  assert.equal(badResp.ok, false);

  send({ id: "turn-1", op: "send_turn", params: { prompt: "Run gate tool" } });
  const turnAck = await collector.waitFor((m) => m.type === "response" && m.id === "turn-1");
  assert.equal(turnAck.ok, true);

  await collector.waitFor((m) => m.type === "event" && m.event === "state_changed" && m.data.to === "Gated");

  send({ id: "ping-gate", op: "ping" });
  const pingResp = await collector.waitFor((m) => m.type === "response" && m.id === "ping-gate");
  assert.equal(pingResp.result.state, "Gated");

  send({ id: "steer-1", op: "steer", params: { content: "Also check X" } });
  const steerResp = await collector.waitFor((m) => m.type === "response" && m.id === "steer-1");
  assert.equal(steerResp.result.queued, true);

  send({ id: "int-1", op: "interrupt", params: { reason: "test_interrupt" } });
  const intResp = await collector.waitFor((m) => m.type === "response" && m.id === "int-1");
  assert.equal(intResp.ok, true);
  assert.equal(interrupted, true);

  await collector.waitFor((m) => m.type === "event" && m.event === "turn_completed");
  await collector.waitFor((m) => m.type === "event" && m.event === "state_changed" && m.data.to === "Idle");
  assert.deepEqual(capturedSteerTexts, ["Also check X"]);

  send({ id: "bye", op: "shutdown" });
  const byeResp = await collector.waitFor((m) => m.type === "response" && m.id === "bye");
  assert.equal(byeResp.result.state, "Closed");
  server.cleanup();
});

test("protocol_utf8_multibyte_split_across_cli_stdout_chunks", async () => {
  const streamedTexts = [];
  const warnings = [];
  const chineseText = "中文多字节边界测试：思考与工具调用完整保留，绝不乱码🚀";

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    emitEvent: (ev) => {
      if (ev.event === "stream_message" && ev.data?.type === "assistant") {
        streamedTexts.push(ev.data.message.content[0].text);
      }
      if (ev.event === "warning") warnings.push(ev);
    },
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: false, version: null, resume_session_at_supported: false, error: "none" },
      cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: "cli",
      can_tail_strip_thinking: false,
      warnings: [],
    }),
    cliSpawn: () => {
      const child = new EventEmitter();
      child.stdin = new PassThrough();
      child.stdout = new PassThrough();
      child.stderr = new PassThrough();
      child.killed = false;
      child.kill = () => {
        child.killed = true;
      };

      const line1 = Buffer.from(
        JSON.stringify({
          type: "assistant",
          uuid: "a-utf8",
          message: { id: "m1", role: "assistant", content: [{ type: "text", text: chineseText }] },
        }) + "\n",
        "utf8",
      );
      const line2 = Buffer.from(
        JSON.stringify({
          type: "result",
          subtype: "success",
          session_id: "s-utf8",
          result: chineseText,
          is_error: false,
        }) + "\n",
        "utf8",
      );
      const combined = Buffer.concat([line1, line2]);

      // 故意在多字节 UTF-8 字符内部切分 chunk（每 5 字节一帧）
      setImmediate(() => {
        for (let off = 0; off < combined.length; off += 5) {
          child.stdout.write(combined.subarray(off, Math.min(off + 5, combined.length)));
        }
        child.stdout.end();
        child.emit("close", 0, null);
      });
      return child;
    },
  });

  await session.initialize();
  const t = await session.sendTurn({ prompt: "utf8 test" });
  const sum = await t.completion;

  assert.equal(warnings.length, 0);
  assert.deepEqual(streamedTexts, [chineseText]);
  assert.equal(sum.result_text, chineseText);
  assert.equal(sum.result_text.includes("\uFFFD"), false);
  await session.stop();
});

test("protocol_cli_interrupt_registers_pending_request_and_warns_on_reject_or_timeout", async () => {
  const warnings = [];
  let childStdinCapture = "";
  let childRef;

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    interruptTimeoutMs: 60,
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev);
    },
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: false, version: null, resume_session_at_supported: false, error: "none" },
      cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: "cli",
      can_tail_strip_thinking: false,
      warnings: [],
    }),
    cliSpawn: () => {
      const child = new EventEmitter();
      child.stdin = new PassThrough();
      child.stdout = new PassThrough();
      child.stderr = new PassThrough();
      child.killed = false;
      child.kill = () => {
        child.killed = true;
      };
      child.stdin.on("data", (d) => {
        childStdinCapture += String(d);
      });
      childRef = child;
      setImmediate(() => {
        child.stdout.write(
          JSON.stringify({
            type: "assistant",
            uuid: "a-gate",
            message: {
              id: "m1",
              role: "assistant",
              content: [{ type: "tool_use", id: "tu1", name: "wait", input: {} }],
            },
          }) + "\n",
        );
      });
      return child;
    },
  });

  await session.initialize();
  const turn = await session.sendTurn({ prompt: "cli interrupt" });

  await new Promise((resolve) => {
    const chk = () => (session.state === SessionState.GATED ? resolve() : setTimeout(chk, 5));
    chk();
  });

  // 1. 发出 interrupt：必须在 PendingRequestTracker 中登记且收到 error control_response 时告警
  const intRes = await session.interrupt("test_reject");
  assert.equal(intRes.transport, "cli");
  assert.ok(session.pendingRequests.has(intRes.request_id));
  assert.ok(childStdinCapture.includes(intRes.request_id));

  childRef.stdout.write(
    JSON.stringify({
      type: "control_response",
      response: { subtype: "error", request_id: intRes.request_id, error: "busy_cannot_interrupt" },
    }) + "\n",
  );
  await assert.rejects(() => intRes.ack_promise, /busy_cannot_interrupt/);
  assert.equal(session.pendingRequests.has(intRes.request_id), false);
  assert.ok(warnings.some((w) => w.data.code === "INTERRUPT_CONTROL_REJECTED"));

  // 2. 再发一次不回包，验证超时告警
  const intRes2 = await session.interrupt("test_timeout");
  await assert.rejects(() => intRes2.ack_promise, /Interrupt timeout/);
  assert.ok(warnings.some((w) => w.data.code === "INTERRUPT_CONTROL_TIMEOUT"));

  childRef.stdout.write(
    JSON.stringify({ type: "result", subtype: "success", session_id: "s-int", result: "ok" }) + "\n",
  );
  childRef.stdout.end();
  childRef.emit("close", 0, null);
  await turn.completion;
  await session.stop();
});

test("protocol_stdin_eof_waits_for_inflight_dispatch_before_stop", async (t) => {
  const tempWork = fs.mkdtempSync(path.join(os.tmpdir(), "hbridge-eof-"));
  t.after(() => fs.rmSync(tempWork, { recursive: true, force: true }));

  const mainPath = path.resolve(HERE, "..", "main.mjs");
  const child = spawn(process.execPath, [mainPath], {
    cwd: tempWork,
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
  const collector = attachLineCollector(child.stdout);

  // 发送 initialize 后立刻关闭 stdin，验证服务端等待在途 initialize 响应写出后再停机退出
  child.stdin.write(JSON.stringify({ id: "init-eof", op: "initialize", params: { cwd: tempWork } }) + "\n");
  child.stdin.end();

  const initResp = await collector.waitFor((m) => m.type === "response" && m.id === "init-eof", 15000);
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, "Idle");

  const exitCode = await new Promise((resolve) => child.on("close", resolve));
  assert.equal(exitCode, 0);
});

test("protocol_real_subprocess_main_mjs_ping_initialize_status_shutdown", async (t) => {
  const tempWork = fs.mkdtempSync(path.join(os.tmpdir(), "hbridge-proc-"));
  t.after(() => fs.rmSync(tempWork, { recursive: true, force: true }));

  const mainPath = path.resolve(HERE, "..", "main.mjs");
  const child = spawn(process.execPath, [mainPath], {
    cwd: tempWork,
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
  const collector = attachLineCollector(child.stdout);

  child.stdin.write(JSON.stringify({ id: "p1", op: "ping" }) + "\n");
  const p1 = await collector.waitFor((m) => m.type === "response" && m.id === "p1", 8000);
  assert.equal(p1.ok, true);
  assert.equal(p1.result.state, "Closed");

  child.stdin.write(JSON.stringify({ id: "init", op: "initialize", params: { cwd: tempWork } }) + "\n");
  const initResp = await collector.waitFor((m) => m.type === "response" && m.id === "init", 15000);
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, "Idle");
  assert.equal(initResp.result.preferred_transport, "sdk");
  assert.equal(initResp.result.capabilities.rewind_available, true);
  assert.equal(initResp.result.capabilities.can_tail_strip_thinking, false);

  child.stdin.write(JSON.stringify({ id: "st", op: "status" }) + "\n");
  const stResp = await collector.waitFor((m) => m.type === "response" && m.id === "st", 5000);
  assert.equal(stResp.result.state, "Idle");

  child.stdin.write(JSON.stringify({ id: "sd", op: "shutdown" }) + "\n");
  const sdResp = await collector.waitFor((m) => m.type === "response" && m.id === "sd", 5000);
  assert.equal(sdResp.result.state, "Closed");

  const exitCode = await new Promise((resolve) => child.on("close", resolve));
  assert.equal(exitCode, 0);
});

test("probe_mjs_import_has_zero_tmpdir_side_effects", async () => {
  const before = new Set(fs.readdirSync(os.tmpdir()).filter((f) => f.startsWith("hprobe-")));
  const mod = await import("../probe.mjs");
  assert.ok(Array.isArray(mod.LEAN));
  const after = fs.readdirSync(os.tmpdir()).filter((f) => f.startsWith("hprobe-"));
  const created = after.filter((f) => !before.has(f));
  assert.deepEqual(created, []);
});

test("protocol_stdout_backpressure_drains_completely_before_flush", async () => {
  const stdin = new PassThrough();
  const chunks = [];
  let delayWrites = true;

  // 低水位线 + 异步延迟写入流，真实触发 write() 返回 false 与 drain 背压
  const slowStdout = new Writable({
    highWaterMark: 16,
    write(chunk, _enc, cb) {
      chunks.push(Buffer.from(chunk));
      if (delayWrites) {
        setTimeout(cb, 15);
      } else {
        cb();
      }
    },
  });

  const server = createBridgeServer({
    stdin,
    stdout: slowStdout,
    stderr: new PassThrough(),
  });

  // 连续写入超出 highWaterMark 的大数据帧
  const bigPayload = "x".repeat(256);
  const p1 = server.writeLine({ type: "response", id: "bp-1", ok: true, result: { data: bigPayload } });
  const p2 = server.writeLine({ type: "response", id: "bp-2", ok: true, result: { data: bigPayload } });
  assert.ok(p1 && p2);

  await server.flushStdout();
  delayWrites = false;

  const fullText = Buffer.concat(chunks).toString("utf8");
  const lines = fullText
    .trim()
    .split("\n")
    .map((l) => JSON.parse(l));
  assert.equal(lines.length, 2);
  assert.equal(lines[0].id, "bp-1");
  assert.equal(lines[0].result.data, bigPayload);
  assert.equal(lines[1].id, "bp-2");
  assert.equal(lines[1].result.data, bigPayload);
  server.cleanup();
});
