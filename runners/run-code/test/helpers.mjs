// A runner process, and the server's side of its protocol.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

export const RUNNER_PATH = fileURLToPath(new URL("../runner.mjs", import.meta.url));

export class RunnerHarness {
  /** `toolHandler` answers the h.* calls; what it throws goes back as their error. */
  constructor(toolHandler = null, runnerPath = RUNNER_PATH) {
    this.toolHandler = toolHandler;
    this.rpcCalls = [];
    this.liveLogs = [];
    /** What the scripts have stored. Each gets it with its call. */
    this.stored = {};
    this.calls = 0;
    this.waiters = new Map();
    this.child = spawn(process.execPath, [runnerPath], { stdio: ["pipe", "pipe", "pipe"] });
    this.stderr = "";
    this.child.stderr.on("data", (d) => {
      this.stderr += String(d);
    });
    this.rl = readline.createInterface({ input: this.child.stdout, crlfDelay: Infinity });
    this.rl.on("line", (line) => {
      if (line.trim()) this.receive(JSON.parse(line));
    });
    this.readyPromise = this.waitFor("ready");
    this.child.on("exit", (code) => this.giveUp(`runner exited early: ${code}, stderr=${this.stderr}`));
  }

  giveUp(reason) {
    for (const { reject } of this.waiters.values()) reject(new Error(reason));
    this.waiters.clear();
  }

  send(obj) {
    this.child.stdin.write(`${JSON.stringify(obj)}\n`);
  }

  receive(msg) {
    if (msg.type === "rpc_call") {
      this.rpcCalls.push(msg);
      void this.answer(msg);
      return;
    }
    if (msg.type === "exec_log") {
      this.liveLogs.push(msg);
      return;
    }
    if (msg.type === "store") {
      if (msg.text === null) delete this.stored[msg.key];
      else this.stored[msg.key] = msg.text;
      return;
    }
    const key = msg.type === "exec_result" ? `exec:${msg.call_id}` : msg.type;
    if (!this.waiters.has(key)) this.giveUp(`nobody waits for ${key}`);
    this.waiters.get(key)?.resolve(msg);
    this.waiters.delete(key);
  }

  async answer(call) {
    const reply = { type: "rpc_result", req_id: call.req_id, call_id: call.call_id };
    try {
      if (!this.toolHandler) throw toolError("CAPABILITY_UNSUPPORTED", "no tool handler");
      this.send({ ...reply, ok: true, value: await this.toolHandler(call) });
    } catch ({ code = "TOOL_ERROR", message, detail }) {
      this.send({ ...reply, ok: false, error: { code, message, detail } });
    }
  }

  waitFor(key) {
    return new Promise((resolve, reject) => {
      const late = setTimeout(() => this.giveUp(`no ${key} within a minute, stderr=${this.stderr}`), 60_000);
      const settle = (end) => (value) => {
        clearTimeout(late);
        end(value);
      };
      this.waiters.set(key, { resolve: settle(resolve), reject: settle(reject) });
    });
  }

  ready() {
    return this.readyPromise;
  }

  exec(callId, code, timeoutMs = 10_000, options = {}) {
    const result = this.waitFor(`exec:${callId}`);
    this.send({ type: "exec", call_id: callId, code, timeout_ms: timeoutMs, stored: this.stored, ...options });
    return result;
  }

  /** The result of a script that must succeed. */
  async run(code) {
    this.calls += 1;
    const result = await this.exec(`run-${this.calls}`, code);
    assert.equal(result.ok, true, JSON.stringify(result));
    return result;
  }

  /** The result of a script that must fail with this error. */
  async fails(errorCode, code, timeoutMs) {
    this.calls += 1;
    const result = await this.exec(`fails-${this.calls}`, code, timeoutMs);
    assert.equal(result.ok, false, JSON.stringify(result));
    assert.equal(result.error.code, errorCode, JSON.stringify(result));
    return result;
  }

  cancel(callId, reason = "test cancel") {
    this.send({ type: "cancel", call_id: callId, code: "CANCELLED", reason });
  }

  async close() {
    if (this.child.exitCode === null && this.child.signalCode === null) {
      const exited = new Promise((resolve) => this.child.once("exit", resolve));
      const kill = setTimeout(() => this.child.kill("SIGKILL"), 1000);
      this.child.stdin.on("error", () => {});
      this.send({ type: "shutdown" });
      await exited;
      clearTimeout(kill);
    }
    this.rl.close();
  }
}

/** A runner that is ready, and ends with the test. */
export async function startRunner(t, toolHandler) {
  const runner = new RunnerHarness(toolHandler);
  t.after(() => runner.close());
  await runner.ready();
  return runner;
}

/** An error as a host tool raises it. */
export function toolError(code, message, detail) {
  return Object.assign(new Error(message), { code, detail });
}

/** Tool and arguments of every h.* call so far. */
export function requests(runner) {
  return runner.rpcCalls.map(({ tool, args }) => [tool, args]);
}

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export const never = () => new Promise(() => {});
