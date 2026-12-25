// The private stdio protocol: characters that arrive in two chunks, pending interrupts and the end of stdin.

import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import path from "node:path";
import { PassThrough, Writable } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { readMessages, startNode } from "../../test/child.mjs";
import { createBridgeServer } from "../main.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SANITIZED_DIR = path.resolve(HERE, "..", "fixtures", "sanitized");

function loadFixture(name) {
  return fs
    .readFileSync(path.join(SANITIZED_DIR, name), "utf8")
    .split(/\r?\n/)
    .filter(Boolean)
    .map((l) => JSON.parse(l));
}

test("protocol_single_reader_nonblocking_steer_and_interrupt_during_gate", async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const collector = readMessages(stdout);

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

      // Chunks of 5 bytes, which cut characters in the middle.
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

  // 1. An interrupt waits for its answer, and an answer with an error gives a warning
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

  // 2. No answer at all gives a warning after the time limit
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

const MAIN = fileURLToPath(new URL("../main.mjs", import.meta.url));

test("the end of stdin waits for the answer of a running initialize", async (t) => {
  const bridge = startNode(t, [MAIN]);
  bridge.send({ id: "init-eof", op: "initialize", params: { cwd: bridge.cwd } });
  bridge.child.stdin.end();

  const initResp = await bridge.waitFor((m) => m.type === "response" && m.id === "init-eof");
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, "Idle");
  assert.equal(await bridge.exited, 0);
});

test("the real bridge process answers ping, initialize, status and shutdown, and then exits", async (t) => {
  const bridge = startNode(t, [MAIN]);
  const call = (id, op, params) => {
    bridge.send({ id, op, params });
    return bridge.waitFor((m) => m.type === "response" && m.id === id);
  };

  const p1 = await call("p1", "ping");
  assert.equal(p1.ok, true);
  assert.equal(p1.result.state, "Closed");

  const initResp = await call("init", "initialize", { cwd: bridge.cwd });
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, "Idle");
  assert.equal(initResp.result.preferred_transport, "sdk");
  assert.equal(initResp.result.capabilities.rewind_available, true);
  assert.equal(initResp.result.capabilities.can_tail_strip_thinking, false);

  assert.equal((await call("st", "status")).result.state, "Idle");
  assert.equal((await call("sd", "shutdown")).result.state, "Closed");
  assert.equal(await bridge.exited, 0);
});

test("protocol_stdout_backpressure_drains_completely_before_flush", async () => {
  const stdin = new PassThrough();
  const chunks = [];
  let delayWrites = true;

  // A small buffer and slow writes: write() returns false and the bridge has to wait for drain.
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

  // Frames larger than the buffer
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
