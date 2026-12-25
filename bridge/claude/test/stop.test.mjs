// The end of a turn, of a session and of the process: a process counts as ended only when its exit is confirmed, and the
// last answers reach the host.

import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { EventEmitter } from "node:events";
import { syncBuiltinESMExports } from "node:module";
import path from "node:path";
import { PassThrough, Writable } from "node:stream";
import test from "node:test";
import { startNode } from "../../test/child.mjs";
import { createBridgeServer, finishBridgeOnEof } from "../main.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";

const selfCheckFn = async () => ({
  sdk: { available: true, resume_session_at_supported: true },
  cli: { available: true, resume_session_at_supported: true },
  preferred_transport: "sdk",
  rewind_available: true,
  can_tail_strip_thinking: true,
  warnings: [],
});
const cliCheck = async () => ({ ...(await selfCheckFn()), preferred_transport: "cli" });
const tick = () => new Promise(setImmediate);
function child(pid = 12345) {
  const c = new EventEmitter();
  Object.assign(c, {
    pid,
    exitCode: null,
    signalCode: null,
    stdin: new PassThrough(),
    stdout: new PassThrough(),
    stderr: new PassThrough(),
  });
  c.kill = () => {};
  return c;
}
function exitChild(c) {
  c.exitCode = 0;
  c.emit("close", 0);
}
function taskkill(c, release) {
  const tk = new EventEmitter();
  release(() => {
    exitChild(c);
    tk.emit("close", 0);
  });
  return tk;
}

test("stop_concurrent_calls_share_promise_and_closed_observer_restart_keeps_new_handles", async () => {
  const c1 = child();
  const c2 = child(12346);
  let activeChild = c1;
  let release;
  let kills = 0;
  let closes = 0;
  let restarted;
  const s = new ClaudeBridgeSession({
    selfCheckFn: cliCheck,
    cliSpawn: () => activeChild,
    taskkillSpawn: () => {
      kills++;
      return taskkill(c1, (r) => {
        release = r;
      });
    },
    emitEvent: (ev) => {
      if (ev.event === "state_changed" && ev.data.to === "Closed" && ++closes === 1) {
        activeChild = c2;
        restarted = s.initialize().then(() => s.sendTurn({ prompt: "new" }));
      }
    },
  });
  if (process.platform !== "win32") {
    c1.kill = () => {
      kills++;
      release = () => exitChild(c1);
    };
    c2.kill = () => exitChild(c2);
  }
  await s.initialize();
  const old = await s.sendTurn({ prompt: "old" });
  const p1 = s.stop("one");
  const p2 = s.stop("two");
  assert.strictEqual(p1, p2);
  await tick();
  await assert.rejects(s.initialize(), { code: "INVALID_STATE_TRANSITION" });
  release();
  await Promise.all([p1, p2]);
  const next = await restarted;
  await old.completion;
  assert.equal(closes, 1);
  assert.equal(kills, 1);
  assert.equal(s.state, SessionState.REQUESTING);
  await assert.rejects(s.sendTurn({ prompt: "duplicate" }), { code: "READER_ALREADY_ACTIVE" });
  // Late traffic from the old process cannot mutate the new generation.
  c1.stdout.write(JSON.stringify({ type: "result", session_id: "stale" }) + "\n");
  assert.notEqual(s.sessionId, "stale");
  c2.stdout.write(JSON.stringify({ type: "result", session_id: "new-session" }) + "\n");
  exitChild(c2);
  await next.completion;
  assert.equal(s.state, SessionState.IDLE);
  await s.stop();
  assert.equal(closes, 2);
});

test("stale_stop_waiting_across_reinitialize_cannot_close_new_generation", async () => {
  const c = child(11111);
  let release;
  c.kill = () => {
    release = () => exitChild(c);
  };
  const s = new ClaudeBridgeSession({
    selfCheckFn: cliCheck,
    cliSpawn: () => c,
    taskkillSpawn: () => {
      if (c.exitCode != null) {
        const tk = new EventEmitter();
        setImmediate(() => tk.emit("close", 0));
        return tk;
      }
      return taskkill(c, (r) => {
        release = r;
      });
    },
  });
  await s.initialize();
  const oldTurn = await s.sendTurn({ prompt: "old" });
  const oldStop = s.stop();
  await tick();
  // An external FSM owner may advance through Closed while cleanup is pending.
  // Defensively verify that the old await cannot close the newer initialization.
  s.transition(SessionState.CLOSED, "external lifecycle advance");
  await s.initialize();
  release();
  await oldStop;
  await oldTurn.completion;
  assert.equal(s.state, SessionState.IDLE);
  await s.stop();
});

test("windows_first_termination_spawns_taskkill_directly_with_numeric_pid_and_tree_flags", {
  skip: process.platform !== "win32",
}, async (t) => {
  const c = child(45678);
  const calls = [];
  let parentKills = 0;
  c.kill = () => {
    parentKills++;
    exitChild(c);
  }; // Would leave a simulated descendant alive.
  const original = childProcess.spawn;
  childProcess.spawn = (...args) => {
    calls.push(args);
    const tk = new EventEmitter();
    setImmediate(() => {
      exitChild(c);
      tk.emit("close", 0);
    });
    return tk;
  };
  syncBuiltinESMExports();
  t.after(() => {
    childProcess.spawn = original;
    syncBuiltinESMExports();
  });
  const s = new ClaudeBridgeSession({ selfCheckFn: cliCheck, cliSpawn: () => c });
  await s.initialize();
  const turn = await s.sendTurn({ prompt: "hold" });
  await s.stop();
  await turn.completion;
  assert.equal(parentKills, 0);
  assert.equal(calls.length, 1);
  const system = path.join(process.env.SystemRoot, "System32");
  assert.equal(calls[0][0], path.join(system, "taskkill.exe"), "never looked up in the workspace");
  assert.deepEqual(calls[0][1], ["/PID", "45678", "/T", "/F"]);
  assert.equal(calls[0][2].shell, false);
});

test("taskkill_success_without_child_exit_enters_failed_and_retains_handle_for_retry", async () => {
  const c = child();
  let confirmsExit = false;
  let attempts = 0;
  const warnings = [];
  c.kill = () => {
    if (confirmsExit) exitChild(c);
  };
  const s = new ClaudeBridgeSession({
    selfCheckFn: cliCheck,
    cliSpawn: () => c,
    killGraceTimeoutMs: 10,
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev.data.code);
    },
    taskkillSpawn: (pid) => {
      attempts++;
      assert.equal(pid, c.pid);
      const tk = new EventEmitter();
      setImmediate(() => {
        if (confirmsExit) exitChild(c);
        tk.emit("close", 0);
      });
      return tk;
    },
  });
  await s.initialize();
  const turn = await s.sendTurn({ prompt: "hold" });
  const first = s.stop();
  assert.strictEqual(first, s.stop());
  await assert.rejects(first, { code: "CHILD_FORCE_KILL_UNCONFIRMED" });
  assert.equal(s.state, SessionState.FAILED);
  assert.ok(warnings.includes("CHILD_FORCE_KILL_UNCONFIRMED"));
  await assert.rejects(s.initialize(), { code: "INVALID_STATE_TRANSITION" });
  confirmsExit = true;
  await s.stop("retry");
  await turn.completion;
  assert.equal(s.state, SessionState.CLOSED);
  if (process.platform === "win32") assert.equal(attempts, 2);
});

test("turn_error_unconfirmed_kill_enters_failed_without_discarding_child", async () => {
  const c = child();
  let done = false;
  let attempts = 0;
  c.kill = () => {
    if (done) exitChild(c);
  };
  const s = new ClaudeBridgeSession({
    selfCheckFn: cliCheck,
    cliSpawn: () => c,
    killGraceTimeoutMs: 10,
    taskkillSpawn: () => {
      attempts++;
      const tk = new EventEmitter();
      setImmediate(() => {
        if (done) exitChild(c);
        tk.emit("close", 0);
      });
      return tk;
    },
  });
  await s.initialize();
  const turn = await s.sendTurn({ prompt: "crash" });
  c.emit("error", new Error("broken stream"));
  await assert.rejects(turn.completion, { code: "CHILD_FORCE_KILL_UNCONFIRMED" });
  assert.equal(s.state, SessionState.FAILED);
  done = true;
  await s.stop();
  if (process.platform === "win32") assert.equal(attempts, 2);
});

test("flush_timeout_warns_and_rpc_shutdown_reports_nonzero_exit", async () => {
  const stderr = new PassThrough();
  let diagnostic = "";
  stderr.on("data", (b) => {
    diagnostic += b;
  });
  const server = createBridgeServer({
    stdin: new PassThrough(),
    stderr,
    stdout: new Writable({ write() {} }),
    flushTimeoutMs: 10,
  });
  void server.writeLine({ test: "blocked" });
  await assert.rejects(server.flushStdout(), { code: "STDOUT_FLUSH_TIMEOUT" });
  assert.match(diagnostic, /STDOUT_FLUSH_TIMEOUT/);
  server.cleanup();
  let finish;
  const exited = new Promise((r) => {
    finish = r;
  });
  const stdin = new PassThrough();
  const rpc = createBridgeServer({
    stdin,
    stderr,
    stdout: new Writable({ write() {} }),
    flushTimeoutMs: 10,
    onShutdown: finish,
  });
  stdin.write(JSON.stringify({ id: "stop", op: "shutdown" }) + "\n");
  assert.equal(await exited, 1);
  rpc.cleanup();
});

test("flush_timeout_eof_executable_path_exits_nonzero_and_warns_on_stderr", async (t) => {
  const mainUrl = new URL("../main.mjs", import.meta.url).href;
  const script =
    `import { PassThrough, Writable } from 'node:stream';
    import { createBridgeServer, finishBridgeOnEof } from ` +
    JSON.stringify(mainUrl) +
    `;
    const server = createBridgeServer({stdin: new PassThrough(), stdout: new Writable({write() {}}), flushTimeoutMs: 10});
    void server.writeLine({blocked: true});
    await finishBridgeOnEof(server);`;
  const bridge = startNode(t, ["--input-type=module", "-e", script]);
  assert.equal(await bridge.exited, 1);
  assert.match(bridge.stderr(), /STDOUT_FLUSH_TIMEOUT/);
});

test("flush_timeout_during_late_initialize_response_also_makes_eof_fail", async () => {
  const stdin = new PassThrough();
  const stderr = new PassThrough();
  let writes = 0;
  let code;
  let diagnostics = "";
  stderr.on("data", (b) => {
    diagnostics += b;
  });
  const server = createBridgeServer({
    stdin,
    stderr,
    flushTimeoutMs: 10,
    stdout: new Writable({
      write(_chunk, _encoding, cb) {
        if (++writes === 1) cb();
      },
    }),
    sessionOptions: {
      selfCheckFn: async () => {
        await tick();
        return selfCheckFn();
      },
    },
  });
  stdin.write(JSON.stringify({ id: "init", op: "initialize" }) + "\n");
  await finishBridgeOnEof(server, {
    stderr,
    exit: (value) => {
      code = value;
    },
  });
  assert.equal(code, 1);
  assert.match(diagnostics, /STDOUT_FLUSH_TIMEOUT/);
});

test("shutdown_runs_onShutdown_in_finally_even_when_stop_throws", async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const out = [];
  stdout.on("data", (chunk) => out.push(String(chunk)));
  let shutdownCode = null;
  const server = createBridgeServer({
    stdin,
    stdout,
    onShutdown: (code) => {
      shutdownCode = code;
    },
    sessionOptions: { selfCheckFn },
  });
  server.session.stop = async () => {
    throw new Error("simulated stop failure");
  };
  stdin.write(JSON.stringify({ id: "sd-1", op: "shutdown", params: {} }) + "\n");
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(shutdownCode, 1);
  assert.match(out.join(""), /simulated stop failure/);
});
