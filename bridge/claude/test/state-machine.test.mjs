// Test strict 8-state FSM, turn generation lock, early EOF rejection, and orphan cleanup on error.

import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { ALLOWED_TRANSITIONS, InvalidStateTransitionError, SessionState } from "../states.mjs";

const OK_SELFCHECK = async () => ({
  checked_at: Date.now(),
  sdk: { available: true, version: "0.3.325", resume_session_at_supported: true, error: null },
  cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
  rewind_available: true,
  preferred_transport: "sdk",
  can_tail_strip_thinking: true,
  warnings: [],
});

test("state_machine_legal_8_state_lifecycle_and_tool_loop", () => {
  const events = [];
  const s = new ClaudeBridgeSession({ emitEvent: (e) => events.push(e) });
  assert.equal(s.state, SessionState.CLOSED);

  s.transition(SessionState.STARTING, "boot");
  s.transition(SessionState.IDLE, "ready");
  s.transition(SessionState.REQUESTING, "turn_1");
  s.transition(SessionState.GATED, "tool_call");
  s.transition(SessionState.REQUESTING, "tool_result");
  s.transition(SessionState.DRAINING, "result");
  s.transition(SessionState.IDLE, "drained");
  s.transition(SessionState.STOPPING, "shutdown");
  s.transition(SessionState.CLOSED, "done");

  assert.equal(s.state, SessionState.CLOSED);
  const changed = events.filter((e) => e.event === "state_changed").map((e) => `${e.data.from}->${e.data.to}`);
  assert.deepEqual(changed, [
    "Closed->Starting",
    "Starting->Idle",
    "Idle->Requesting",
    "Requesting->Gated",
    "Gated->Requesting",
    "Requesting->Draining",
    "Draining->Idle",
    "Idle->Stopping",
    "Stopping->Closed",
  ]);
});

test("state_machine_rejects_illegal_transitions_without_silence", () => {
  const errors = [];
  const s = new ClaudeBridgeSession({
    emitEvent: (e) => {
      if (e.event === "error") errors.push(e);
    },
  });

  const illegalPairs = [
    [SessionState.CLOSED, SessionState.IDLE],
    [SessionState.CLOSED, SessionState.REQUESTING],
    [SessionState.IDLE, SessionState.GATED],
    [SessionState.IDLE, SessionState.CLOSED],
    [SessionState.GATED, SessionState.IDLE],
    [SessionState.REQUESTING, SessionState.IDLE],
    [SessionState.FAILED, SessionState.IDLE],
    [SessionState.UNCERTAIN, SessionState.REQUESTING],
  ];
  for (const [from, to] of illegalPairs) {
    assert.ok(!ALLOWED_TRANSITIONS[from].includes(to), `expected ${from}->${to} illegal`);
  }

  assert.throws(
    () => s.transition(SessionState.REQUESTING, "bad"),
    (err) => err instanceof InvalidStateTransitionError && err.code === "INVALID_STATE_TRANSITION",
  );
  assert.equal(s.state, SessionState.CLOSED);
  assert.equal(errors.length, 1);

  s.transition(SessionState.STARTING, "ok");
  s.transition(SessionState.IDLE, "ok");
  assert.throws(() => s.transition(SessionState.GATED, "skip"), InvalidStateTransitionError);
  assert.equal(s.state, SessionState.IDLE);

  s.transition(SessionState.REQUESTING, "req");
  s.transition(SessionState.GATED, "gate");
  assert.throws(() => s.transition(SessionState.IDLE, "skip_draining"), InvalidStateTransitionError);
  assert.equal(s.state, SessionState.GATED);

  s.transition(SessionState.UNCERTAIN, "crash");
  assert.throws(() => s.transition(SessionState.REQUESTING, "retry"), InvalidStateTransitionError);
  assert.throws(() => s.transition(SessionState.IDLE, "recover"), InvalidStateTransitionError);
  assert.equal(s.state, SessionState.UNCERTAIN);
});

test("state_machine_send_turn_rejected_in_gated_and_initialize_rejected_in_idle_before_mutation", async () => {
  const s = new ClaudeBridgeSession({ cwd: "/safe/orig", selfCheckFn: OK_SELFCHECK });
  await s.initialize();
  assert.equal(s.cwd, "/safe/orig");

  // initialize in Idle must fail before it changes cwd
  await assert.rejects(
    () => s.initialize({ cwd: "/polluted/path", model: "bad-model" }),
    (err) => err.code === "INVALID_STATE_TRANSITION",
  );
  assert.equal(s.cwd, "/safe/orig");
  assert.equal(s.model, null);
  assert.equal(s.state, SessionState.IDLE);

  // sendTurn in Gated must throw, not go on to Requesting
  s.transition(SessionState.REQUESTING, "manual_req");
  s.transition(SessionState.GATED, "manual_gate");
  await assert.rejects(
    () => s.sendTurn({ prompt: "sneak" }),
    (err) => err.code === "INVALID_STATE_TRANSITION",
  );
  assert.equal(s.state, SessionState.GATED);
  await s.stop();
});

test("state_machine_initialize_races_with_stop_cleanly", async () => {
  let releaseCheck;
  const checkGate = new Promise((r) => {
    releaseCheck = r;
  });

  const s = new ClaudeBridgeSession({
    selfCheckFn: async () => {
      await checkGate;
      return OK_SELFCHECK();
    },
  });

  const initPromise = s.initialize();
  assert.equal(s.state, SessionState.STARTING);
  await s.stop("abort_boot");
  assert.equal(s.state, SessionState.CLOSED);

  releaseCheck();
  await assert.rejects(
    () => initPromise,
    (err) => err.code === "SESSION_STOPPED",
  );
  assert.equal(s.state, SessionState.CLOSED);
});

test("state_machine_enforces_single_reader_and_generation_isolation_across_stop", async () => {
  let releaseTurn1;
  const turn1Hold = new Promise((r) => {
    releaseTurn1 = r;
  });

  let callCount = 0;
  let releaseTurn2;
  const turn2Hold = new Promise((r) => {
    releaseTurn2 = r;
  });

  const s = new ClaudeBridgeSession({
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () => {
      callCount++;
      if (callCount === 1) {
        return (async function* () {
          yield { type: "system", subtype: "init", session_id: "s1" };
          await turn1Hold;
          yield { type: "result", subtype: "success", session_id: "s1", result: "r1", is_error: false };
        })();
      }
      return (async function* () {
        yield { type: "system", subtype: "init", session_id: "s2" };
        await turn2Hold;
        yield { type: "result", subtype: "success", session_id: "s2", result: "r2", is_error: false };
      })();
    },
  });

  await s.initialize();
  const t1 = await s.sendTurn({ prompt: "turn 1" });
  await assert.rejects(
    () => s.sendTurn({ prompt: "concurrent" }),
    (err) => err.code === "READER_ALREADY_ACTIVE",
  );

  // A new turn starts after stop(), then the stream of the old one ends: its clean-up must not free the reader.
  await s.stop("restart");
  assert.equal(s.state, SessionState.CLOSED);
  await s.initialize();
  const t2 = await s.sendTurn({ prompt: "turn 2" });

  releaseTurn1();
  await t1.completion.catch(() => {});

  // The new turn still is the only reader.
  await assert.rejects(
    () => s.sendTurn({ prompt: "concurrent_on_t2" }),
    (err) => err.code === "READER_ALREADY_ACTIVE",
  );

  releaseTurn2();
  await t2.completion;
  assert.equal(s.state, SessionState.IDLE);
  await s.stop();
});

test("state_machine_sdk_early_eof_without_result_enters_uncertain_not_idle", async () => {
  const s = new ClaudeBridgeSession({
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "s-eof" };
        yield {
          type: "assistant",
          uuid: "a-partial",
          message: { id: "m1", role: "assistant", content: [{ type: "text", text: "partial" }] },
        };
        // The stream ends without a result.
      })(),
  });

  await s.initialize();
  const t = await s.sendTurn({ prompt: "eof test" });
  await assert.rejects(
    () => t.completion,
    (err) => err.code === "SDK_EOF_WITHOUT_RESULT",
  );
  assert.equal(s.state, SessionState.UNCERTAIN);
  await s.stop();
});

test("state_machine_cli_stream_error_not_swallowed_and_kills_child_no_orphan", async () => {
  let childKilled = false;
  let sdkClosed = false;
  let sdkAborted = false;

  // 1. CLI: an error in the stream is not taken for a line that is no JSON, and the process is ended
  let streamCalls = 0;
  const sCli = new ClaudeBridgeSession({
    emitEvent: (ev) => {
      if (ev.event === "stream_message" && ++streamCalls === 1) {
        throw new Error("Injected stream handler failure");
      }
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
        childKilled = true;
        child.killed = true;
        child.emit("close", 1, "SIGTERM");
      };
      setImmediate(() => {
        child.stdout.write(
          JSON.stringify({
            type: "assistant",
            uuid: "a1",
            message: { id: "m1", role: "assistant", content: [{ type: "tool_use", id: "tu1", name: "x", input: {} }] },
          }) + "\n",
        );
      });
      return child;
    },
  });

  await sCli.initialize();
  const cliTurn = await sCli.sendTurn({ prompt: "bad stream" });
  await assert.rejects(() => cliTurn.completion, /Injected stream handler failure/);
  assert.equal(childKilled, true);
  assert.equal(sCli.state, SessionState.UNCERTAIN);
  await sCli.stop();

  // 2. SDK: the query is aborted and closed, so that nothing goes on in the background
  const sSdk = new ClaudeBridgeSession({
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: ({ options }) => {
      options.abortController.signal.addEventListener("abort", () => {
        sdkAborted = true;
      });
      const gen = (async function* () {
        yield {
          type: "assistant",
          uuid: "a1",
          message: { id: "m1", role: "assistant", content: [{ type: "tool_use", id: "tu1", name: "wait", input: {} }] },
        };
        throw new Error("SDK transport crashed mid-turn");
      })();
      gen.close = () => {
        sdkClosed = true;
      };
      return gen;
    },
  });

  await sSdk.initialize();
  const sdkTurn = await sSdk.sendTurn({ prompt: "crash sdk" });
  await assert.rejects(() => sdkTurn.completion, /SDK transport crashed mid-turn/);
  assert.equal(sdkAborted, true);
  assert.equal(sdkClosed, true);
  assert.equal(sSdk.state, SessionState.UNCERTAIN);
  await sSdk.stop();
});

test("state_machine_sdk_loader_generation_race_discards_stale_query", async () => {
  let releaseLoader;
  const loaderGate = new Promise((r) => {
    releaseLoader = r;
  });
  let sdkQueryCalled = 0;

  const s = new ClaudeBridgeSession({
    selfCheckFn: OK_SELFCHECK,
    sdkQueryLoader: async () => {
      await loaderGate;
      return () => {
        sdkQueryCalled++;
        return (async function* () {
          yield { type: "result", subtype: "success", session_id: "stale", result: "x" };
        })();
      };
    },
  });

  await s.initialize();
  const t1 = await s.sendTurn({ prompt: "slow loader" });
  await s.stop("abort_while_loading");
  assert.equal(s.state, SessionState.CLOSED);

  releaseLoader();
  await t1.completion;
  assert.equal(sdkQueryCalled, 0);
  assert.equal(s.state, SessionState.CLOSED);
});

test("state_machine_child_exit_wait_and_force_tree_kill_on_timeout", async () => {
  const warnings = [];
  const taskkillPids = [];
  const killSignals = [];
  let childRef;

  const s = new ClaudeBridgeSession({
    killGraceTimeoutMs: 30,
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
      child.pid = 43210;
      child.stdin = new PassThrough();
      child.stdout = new PassThrough();
      child.stderr = new PassThrough();
      child.exitCode = null;
      child.signalCode = null;
      child.killed = false;
      child.kill = (sig) => {
        killSignals.push(sig || "SIGTERM");
        // Ignores the first signal, so that the time limit ends in a kill.
        if (sig === "SIGKILL") {
          child.exitCode = 1;
          child.emit("close", 1, "SIGKILL");
        }
      };
      childRef = child;
      setImmediate(() => {
        child.stdout.write(
          JSON.stringify({
            type: "assistant",
            uuid: "a1",
            message: { id: "m1", role: "assistant", content: [{ type: "tool_use", id: "tu1", name: "w", input: {} }] },
          }) + "\n",
        );
        // An error of the stream starts the clean-up.
        child.emit("error", new Error("Simulated stream failure"));
      });
      return child;
    },
    taskkillSpawn: (pid) => {
      taskkillPids.push(pid);
      const tk = new EventEmitter();
      setImmediate(() => {
        childRef.exitCode = 1;
        childRef.emit("close", 1, "SIGKILL");
        tk.emit("close", 0);
      });
      return tk;
    },
  });

  await s.initialize();
  const t = await s.sendTurn({ prompt: "hang child" });
  await assert.rejects(() => t.completion, /Simulated stream failure/);

  if (process.platform === "win32") {
    assert.deepEqual(taskkillPids, [43210]);
    assert.deepEqual(killSignals, []); // First operation must kill the entire tree.
  } else {
    assert.ok(killSignals.includes("SIGTERM"));
    assert.ok(warnings.some((w) => w.data.code === "CHILD_KILL_TIMEOUT_FORCE_TREE"));
    assert.ok(killSignals.includes("SIGKILL"));
  }
  assert.equal(s.state, SessionState.UNCERTAIN);
  await s.stop();
});
