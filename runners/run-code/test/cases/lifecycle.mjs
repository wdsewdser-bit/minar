// Start, end, timeout and cancel of a call, and what it leaves behind.
import assert from "node:assert/strict";
import { once } from "node:events";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { never, RUNNER_PATH, RunnerHarness, sleep, startRunner, toolError } from "../helpers.mjs";

/** A runner with a worker that does what the real one never should. */
async function runnerWithWorker(t, code) {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), "run-code-runner-"));
  await fs.copyFile(RUNNER_PATH, path.join(dir, "runner.mjs"));
  await fs.writeFile(path.join(dir, "sandbox_worker.mjs"), code);
  const runner = new RunnerHarness(null, path.join(dir, "runner.mjs"));
  t.after(async () => {
    await runner.close();
    await fs.rm(dir, { recursive: true, force: true });
  });
  return runner;
}

test("a runner whose worker cannot load says why and never reports ready", async (t) => {
  const runner = await runnerWithWorker(t, 'throw new Error("broken install");');
  const closed = once(runner.child, "close");
  await assert.rejects(runner.ready(), /runner exited early: 1/);
  await closed;
  assert.match(runner.stderr, /sandbox worker did not start: broken install/);
});

test("a worker that breaks down fails its call only: the next one gets a new worker", async (t) => {
  const runner = await runnerWithWorker(
    t,
    `
      import { parentPort, workerData } from "node:worker_threads";
      parentPort.on("message", ({ call_id, code }) => {
        parentPort.postMessage({ type: "log_line", call_id, line: "started", truncated: false });
        if (code === "throw") throw new Error("no memory");
        if (code === "exit") process.exit(3);
        parentPort.postMessage({ type: "exec_result", call_id, ok: true, value: workerData.workerGen });
      });
      parentPort.postMessage({ type: "ready" });
    `,
  );
  await runner.ready();
  assert.equal((await runner.run("return")).value, 1);
  for (const [code, reason] of [
    ["throw", "no memory"],
    ["exit", "it exited with code 3"],
  ]) {
    const { error, logs } = await runner.fails("WORKER_ERROR", code);
    assert.deepEqual([error.message, logs], [`the sandbox worker ended: ${reason}`, ["started"]]);
  }
  assert.equal((await runner.run("return")).value, 3);
});

test("calls share one warm worker until one of them runs out of time", async (t) => {
  const runner = await startRunner(t, () => "text");
  // The id of a host call names the worker that made it: req_<worker>_<call>.
  const worker = () => runner.rpcCalls.at(-1).req_id.split("_")[1];
  await runner.run('await h.read("a.txt");');
  for (const endless of ["while (true) {}", "await read; while (true) {}", "await new Promise(() => {});"]) {
    const warm = worker();
    const { error } = await runner.fails("TIMEOUT", `const read = h.read("a.txt"); ${endless}`, 150);
    assert.deepEqual([error.message, worker()], ["run_code exceeded timeout of 150ms", warm], endless);
    await runner.run('await h.read("a.txt");');
    assert.notEqual(worker(), warm, endless);
  }
});

test("the time limit of a call ends with the call", async (t) => {
  const runner = await startRunner(t);
  await runner.exec("quick", "return 1;", 50);
  const { value } = await runner.run("await new Promise((resolve) => setTimeout(resolve, 150)); return 2;");
  assert.equal(value, 2);
});

test("a cancel ends a script that loops for ever, and keeps its logs", async (t) => {
  let looping;
  const runner = await startRunner(t, () => looping.resolve());
  const { pid } = await runner.ready();
  for (const [log, lines, dropped] of [
    ['console.log("before");', 1, []],
    ['console.log("a".repeat(300_000));', 1, [true, 0, 0]],
    ['for (let i = 0; i < 501; i++) console.log(i); console.error("last");', 500, [true, 2, 1]],
  ]) {
    looping = Promise.withResolvers();
    const call = runner.exec(log, `await 0; ${log} h.read("a.txt"); while (true) {}`);
    await looping.promise;
    const start = Date.now();
    runner.cancel(log);
    const { error, logs, logs_truncated: truncated, dropped_log_calls: all, dropped_error_calls: errors } = await call;
    assert.ok(Date.now() - start < 2000, "a cancel does not wait for the script");
    assert.deepEqual([error.code, logs.length], ["CANCELLED", lines], log);
    assert.deepEqual(
      [truncated, all, errors].filter((count) => count !== undefined),
      dropped,
      log,
    );
  }
  assert.equal((await runner.run("return 'healthy';")).value, "healthy");
  assert.equal(runner.child.pid, pid);
});

test("cancel ends the call, and its timers reach no tool any more", async (t) => {
  const started = Promise.withResolvers();
  const runner = await startRunner(t, () => {
    started.resolve();
    return never();
  });
  const call = runner.exec(
    "cancelled",
    `
      let aborted = false;
      h.signal.addEventListener("abort", () => { aborted = true; });
      setTimeout(() => h.read("after-cancel.txt"), 30);
      try {
        await h.bash("long");
      } catch (e) {
        return { aborted, err: e.code };
      }
      return { aborted };
    `,
  );
  await started.promise;
  const calls = runner.rpcCalls.length;
  runner.cancel("cancelled", "turn cancelled");
  const { ok, error } = await call;
  assert.deepEqual([ok, error.code], [false, "CANCELLED"]);
  await sleep(80);
  assert.equal(runner.rpcCalls.length, calls);
});

test("a script left running by a timeout or cancel cannot stall the next call", async (t) => {
  let called = Promise.withResolvers();
  const runner = await startRunner(t, () => {
    called.resolve();
    return never();
  });
  const { pid } = await runner.ready();
  const retryLoop = "for (;;) { try { await h.bash('x'); } catch {} }";

  const timedOut = await runner.fails("TIMEOUT", retryLoop, 80);
  assert.equal("abandoned" in timedOut, false);
  await runner.run("return 1;");

  called = Promise.withResolvers();
  const cancelled = runner.exec("retry-cancel", retryLoop);
  await called.promise;
  runner.cancel("retry-cancel");
  assert.equal((await cancelled).error.code, "CANCELLED");
  await runner.run("return 2;");
  assert.equal(runner.child.pid, pid);
});

test("callbacks that come after the end of a call reach no tool", async (t) => {
  const runner = await startRunner(t, ({ tool }) => ({ ok: true, tool }));
  const { value } = await runner.run(`
    setTimeout(() => h.read("late-timeout.txt"), 20);
    setInterval(() => h.read("late-interval.txt"), 10);
    new Promise((resolve) => setTimeout(resolve, 15)).then(() => h.read("late-promise.txt"));
    // A call nobody waits for, which asks for another one when it is done.
    const dangling = h.bash("sleep 1");
    dangling.then(() => h.read("late-dangling-then.txt")).catch(() => h.read("late-dangling-catch.txt"));
    return "returned-early";
  `);
  assert.equal(value, "returned-early");
  const calls = runner.rpcCalls.length;
  await sleep(120);
  assert.equal(runner.rpcCalls.length, calls, JSON.stringify(runner.rpcCalls));

  // The engine keeps this wait, not the runner: it ends during the next call.
  await runner.run(`
    Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 250).value.then(() => {
      console.log("late-log");
      h.read("late-wait.txt");
      throw new Error("late failure");
    });
  `);
  const next = await runner.run("await new Promise((resolve) => setTimeout(resolve, 400));");
  assert.deepEqual([next.logs, runner.rpcCalls.length], [[], calls]);
});

test("timers that never ran are reported when the script has no other output", async (t) => {
  const runner = await startRunner(t);
  const { warnings } = await runner.run('setTimeout(() => console.log("late"), 1000);');
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /1 timer\(s\) .*never ran.*await/);
  for (const quiet of [
    "return await Promise.race([7, new Promise((resolve) => setTimeout(resolve, 1000))]);",
    "await new Promise((resolve) => setTimeout(resolve, 1));",
    "clearTimeout(setTimeout(() => {}, 1000));",
  ]) {
    assert.equal("warnings" in (await runner.run(quiet)), false, quiet);
  }
});

test("a result waits for the calls the script did not await, and their failure is its failure", async (t) => {
  let written = false;
  let write = async () => {
    await sleep(35);
    written = true;
    return { ok: true };
  };
  const runner = await startRunner(t, () => write());
  const code = 'h.write("a.txt", "x"); return "done";';

  const done = await runner.run(code);
  assert.equal(done.value, "done");
  assert.equal(written, true);
  assert.deepEqual(
    done.drained_rpcs.map(({ ok }) => ok),
    [true],
  );

  write = async () => {
    await sleep(35);
    throw toolError("PERMISSION_DENIED", "PERMISSION_DENIED: rejected", { path: "a.txt" });
  };
  const denied = await runner.fails("PERMISSION_DENIED", code);
  assert.equal(denied.error.detail.path, "a.txt");

  write = never;
  await runner.fails("TIMEOUT", code, 80);
});

test("after its return a script can neither log nor change its result", async (t) => {
  const runner = await startRunner(t, async ({ tool }) => {
    await sleep(tool === "h.read" ? 15 : 60);
    return { ok: true };
  });
  const res = await runner.run(`
    const out = { status: "clean" };
    console.log("before-return");
    const fast = h.read("fast.txt");
    h.write("slow.txt", "payload");
    fast.then(() => {
      console.log("log-from-drained-rpc");
      out.status = "mutated-by-rpc";
    });
    Promise.resolve().then(() => Promise.resolve().then(() => {
      console.log("log-from-draining-microtask");
      out.status = "mutated-by-microtask";
    }));
    return out;
  `);
  assert.deepEqual(res.value, { status: "clean" });
  assert.deepEqual(res.logs, ["before-return"]);
  assert.equal(res.drained_rpcs.length, 2);
});

test("a failed or never issued h.* call is reported even when the script did not await it", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) => {
    if (tool === "h.edit") throw toolError("ANCHOR_MISMATCH", "anchor not found", { path: args.path });
    return { path: args.path, content: "x" };
  });

  // The edit fails while the script is busy with something else.
  const failed = await runner.fails(
    "ANCHOR_MISMATCH",
    'h.edit("a.txt", [], "r1"); await h.read("b.txt"); return "done";',
  );
  assert.match(failed.error.message, /anchor not found[\s\S]*await/);
  assert.equal(failed.error.detail.path, "a.txt");

  // So does a promise of the script itself, whatever its class.
  for (const own of ["Promise", "(class extends Promise {})"]) {
    const lost = await runner.fails("Error", `${own}.reject(new Error("lost")); return "done";`);
    assert.match(lost.error.message, /^lost\n[\s\S]*await/, own);
  }

  // The edit is attempted only after the script has returned. It gets no answer, or this loop would never end.
  const issued = runner.rpcCalls.length;
  const never = await runner.fails(
    "CALL_NOT_AWAITED",
    `
      const persistent = async (path) => {
        for (;;) {
          await null;
          try {
            return await h.edit(path, [], "r1");
          } catch {}
        }
      };
      ["a.txt"].forEach((path) => Promise.resolve().then(() => null).then(() => persistent(path)));
      return "done";
    `,
  );
  assert.match(never.error.message, /^h\.edit was called after the script had returned/);
  assert.equal(runner.rpcCalls.length, issued);

  // The reads land, but the code waiting for them never resumes.
  const dropped = await runner.run(
    `["a.txt", "b.txt"].forEach(async (f) => { await h.read(f); await h.write(f, "y"); }); return "done";`,
  );
  assert.equal(dropped.value, "done");
  assert.equal(dropped.warnings.length, 1);
  assert.match(dropped.warnings[0], /2 h\.\* call.*h\.read x2.*await/);

  // Handling the failure later, or on purpose, stays a success without noise.
  const handled = await runner.run(`
    const p = h.edit("a.txt", [], "r1");
    await h.read("b.txt");
    const code = await p.catch((e) => e.code);
    h.edit("a.txt", [], "r1").catch(() => {});
    await h.read("c.txt");
    return code;
  `);
  assert.equal(handled.value, "ANCHOR_MISMATCH");
  assert.equal("warnings" in handled, false);

  // Leftovers of one call never leak into the next one.
  await runner.run("return 1;");
});

test("an error thrown in queueMicrotask ends neither the call nor the worker", async (t) => {
  const runner = await startRunner(t);
  const awaited = await runner.run(`
    queueMicrotask(() => { throw new Error("boom in microtask"); });
    await new Promise((r) => setTimeout(r, 10));
    return "survived-after-await";
  `);
  assert.equal(awaited.value, "survived-after-await");
  const immediate = await runner.run(`
    queueMicrotask(() => { throw new TypeError("boom on immediate return"); });
    return "survived-immediate";
  `);
  assert.equal(immediate.value, "survived-immediate");
  assert.equal((await runner.run("return 42;")).value, 42);
});
