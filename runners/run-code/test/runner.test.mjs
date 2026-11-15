import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import path from "node:path";
import readline from "node:readline";
import test from "node:test";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const RUNNER_PATH = path.resolve(__dirname, "../runner.mjs");

class RunnerHarness {
  constructor(toolHandler = null) {
    this.toolHandler = toolHandler;
    this.rpcCalls = [];
    this.child = spawn(process.execPath, [RUNNER_PATH], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.stderr = "";
    this.child.stderr.on("data", (d) => {
      this.stderr += String(d);
    });
    this.waiters = new Map();
    this.readyPromise = new Promise((resolve, reject) => {
      this._resolveReady = resolve;
      this._rejectReady = reject;
    });
    this.rl = readline.createInterface({ input: this.child.stdout, crlfDelay: Infinity });
    this.rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      const msg = JSON.parse(trimmed);
      if (msg.type === "ready") {
        this._resolveReady(msg);
        return;
      }
      if (msg.type === "pong") {
        const w = this.waiters.get(`pong:${msg.id ?? ""}`);
        if (w) {
          this.waiters.delete(`pong:${msg.id ?? ""}`);
          w.resolve(msg);
        }
        return;
      }
      if (msg.type === "rpc_call") {
        this.rpcCalls.push(msg);
        Promise.resolve()
          .then(async () => {
            if (!this.toolHandler) {
              throw Object.assign(new Error("no tool handler"), { code: "CAPABILITY_UNSUPPORTED" });
            }
            return await this.toolHandler(msg);
          })
          .then(
            (value) => {
              this.send({
                type: "rpc_result",
                req_id: msg.req_id,
                call_id: msg.call_id,
                ok: true,
                value,
              });
            },
            (err) => {
              this.send({
                type: "rpc_result",
                req_id: msg.req_id,
                call_id: msg.call_id,
                ok: false,
                error: {
                  code: err?.code || "TOOL_ERROR",
                  message: err?.message || String(err),
                  detail: err?.detail,
                },
              });
            },
          );
        return;
      }
      if (msg.type === "exec_result") {
        const w = this.waiters.get(`exec:${msg.call_id}`);
        if (w) {
          this.waiters.delete(`exec:${msg.call_id}`);
          w.resolve(msg);
        }
      }
    });
    this.child.on("exit", (code) => {
      this._rejectReady?.(new Error(`runner exited early: ${code}, stderr=${this.stderr}`));
      for (const w of this.waiters.values()) {
        w.reject(new Error(`runner exited: ${code}`));
      }
      this.waiters.clear();
    });
  }

  send(obj) {
    this.child.stdin.write(JSON.stringify(obj) + "\n");
  }

  async ready() {
    return await this.readyPromise;
  }

  ping(id = "p1") {
    return new Promise((resolve, reject) => {
      this.waiters.set(`pong:${id}`, { resolve, reject });
      this.send({ type: "ping", id });
    });
  }

  exec(callId, code, timeoutMs = 5000) {
    return new Promise((resolve, reject) => {
      this.waiters.set(`exec:${callId}`, { resolve, reject });
      this.send({ type: "exec", call_id: callId, code, timeout_ms: timeoutMs });
    });
  }

  cancel(callId, reason = "test cancel") {
    this.send({ type: "cancel", call_id: callId, reason });
  }

  async close() {
    if (this.child.exitCode === null) {
      try {
        this.send({ type: "shutdown" });
      } catch {
        // ignore
      }
      await new Promise((resolve) => {
        const t = setTimeout(() => {
          this.child.kill("SIGKILL");
          resolve();
        }, 1000);
        this.child.once("exit", () => {
          clearTimeout(t);
          resolve();
        });
      });
    }
    this.rl.close();
  }
}

test("warm runner wakeup latency and persistent reuse", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  const ready = await runner.ready();
  assert.ok(ready.pid > 0);

  // Warmup exec
  const w0 = await runner.exec("c0", "return 1 + 1;");
  assert.equal(w0.ok, true);
  assert.equal(w0.value, 2);

  const samples = [];
  for (let i = 1; i <= 5; i++) {
    const t0 = process.hrtime.bigint();
    const res = await runner.exec(`warm-${i}`, `return ${i} * 10;`);
    const elapsedMs = Number(process.hrtime.bigint() - t0) / 1_000_000;
    samples.push(elapsedMs);
    assert.equal(res.ok, true);
    assert.equal(res.value, i * 10);
  }
  const avgMs = samples.reduce((a, b) => a + b, 0) / samples.length;
  console.log(`[W12] warm runner exec avg=${avgMs.toFixed(2)}ms samples=[${samples.map((x) => x.toFixed(2)).join(", ")}]`);
  assert.ok(avgMs < 50, `expected warm exec to be fast, got avg=${avgMs}ms`);
});

test("vm.createContext isolates globals, prototypes, and host process", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const r1 = await runner.exec(
    "iso-1",
    `
      globalThis.leakedSecret = "secret-from-call-1";
      var leakedVar = 999;
      Object.prototype.pollutedFlag = "bad";
      console.log("hello", 42);
      return {
        hasProcess: typeof process !== "undefined",
        hasRequire: typeof require !== "undefined",
        secret: globalThis.leakedSecret,
      };
    `,
  );
  assert.equal(r1.ok, true);
  assert.deepEqual(r1.value, {
    hasProcess: false,
    hasRequire: false,
    secret: "secret-from-call-1",
  });
  assert.deepEqual(r1.logs, ["hello 42"]);

  const r2 = await runner.exec(
    "iso-2",
    `
      return {
        globalType: typeof globalThis.leakedSecret,
        bareType: typeof leakedSecret,
        varType: typeof leakedVar,
        protoProp: ({}).pollutedFlag === undefined,
      };
    `,
  );
  assert.equal(r2.ok, true);
  assert.deepEqual(r2.value, {
    globalType: "undefined",
    bareType: "undefined",
    varType: "undefined",
    protoProp: true,
  });

  // Dynamic import() must be blocked
  const r3 = await runner.exec("iso-3", `await import("node:fs");`);
  assert.equal(r3.ok, false);
});

test("globalThis.h forwards IPC calls and propagates gateway/permission errors", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.read") {
      return { path: msg.args.path, rev_short: "abcd1234", content: "REAL_DATA" };
    }
    if (msg.tool === "h.edit") {
      return { path: msg.args.path, expected_rev: msg.args.expected_rev, ok: true };
    }
    if (msg.tool === "h.write") {
      throw Object.assign(new Error("PERMISSION_DENIED: write blocked"), {
        code: "PERMISSION_DENIED",
        detail: { path: msg.args.path },
      });
    }
    return { tool: msg.tool, args: msg.args };
  });
  t.after(() => runner.close());
  await runner.ready();

  const res = await runner.exec(
    "ipc-1",
    `
      const f = await h.read("a.txt", { start: 1, end: 10 });
      const ed = await h.edit("a.txt", [{ start: 1, end: 1, old_anchor: "x", new_text: "y" }], { expected_rev: f.rev_short });
      const gr = await h.grep("REAL", { glob: "*.txt" });
      const gl = await h.glob("**/*.txt", { path: "." });
      const sh = await h.bash("echo hi", { timeout_ms: 1000 });
      let denied = null;
      try {
        await h.write("b.txt", "data");
      } catch (e) {
        denied = { code: e.code, msg: e.message };
      }
      return { f, ed, gr, gl, sh, denied };
    `,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.equal(res.value.f.content, "REAL_DATA");
  assert.equal(res.value.ed.expected_rev, "abcd1234");
  assert.equal(res.value.gr.tool, "h.grep");
  assert.equal(res.value.gl.tool, "h.glob");
  assert.equal(res.value.sh.tool, "h.bash");
  assert.equal(res.value.denied.code, "PERMISSION_DENIED");
});

test("h.mcp_call and h.read_skill return explicit CAPABILITY_UNSUPPORTED error", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const res = await runner.exec(
    "unsup-1",
    `
      const results = {};
      for (const [k, fn] of [
        ["mcp_list", () => h.mcp_list()],
        ["mcp_call", () => h.mcp_call("srv", "tool", {})],
        ["read_skill", () => h.read_skill("foo")],
        ["subagent", () => h.subagent({ brief: "test" })],
      ]) {
        try {
          await fn();
          results[k] = "unexpected_ok";
        } catch (e) {
          results[k] = { code: e.code, message: e.message };
        }
      }
      return results;
    `,
  );
  assert.equal(res.ok, true);
  assert.equal(res.value.mcp_list.code, "CAPABILITY_UNSUPPORTED");
  assert.equal(res.value.mcp_call.code, "CAPABILITY_UNSUPPORTED");
  assert.equal(res.value.read_skill.code, "CAPABILITY_UNSUPPORTED");
  assert.equal(res.value.subagent.code, "CAPABILITY_UNSUPPORTED");
  assert.equal(runner.rpcCalls.length, 0);
});

test("late setTimeout, setInterval, and delayed Promise callbacks are revoked after call ends", async (t) => {
  const runner = new RunnerHarness(async (msg) => ({ ok: true, tool: msg.tool }));
  t.after(() => runner.close());
  await runner.ready();

  const res = await runner.exec(
    "late-1",
    `
      setTimeout(() => {
        h.read("late-timeout.txt");
      }, 20);
      setInterval(() => {
        h.read("late-interval.txt");
      }, 10);
      new Promise((resolve) => setTimeout(resolve, 15)).then(() => {
        return h.read("late-promise.txt");
      });
      // Unawaited IPC call whose catch/then attempts another IPC after call settles
      const dangling = h.bash("sleep 1");
      dangling.then(() => h.read("late-dangling-then.txt")).catch(() => h.read("late-dangling-catch.txt"));
      return "returned-early";
    `,
  );
  assert.equal(res.ok, true);
  assert.equal(res.value, "returned-early");
  const countAtFinish = runner.rpcCalls.length;
  // Wait long enough for any unrevoked timers/promises to fire
  await new Promise((r) => setTimeout(r, 120));
  assert.equal(
    runner.rpcCalls.length,
    countAtFinish,
    `late timers/promises must not emit IPC after call completion; got ${JSON.stringify(runner.rpcCalls)}`,
  );
});

test("timeout catches async hang and sync infinite loop without breaking runner", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const rAsync = await runner.exec("to-async", "await new Promise(() => {});", 60);
  assert.equal(rAsync.ok, false);
  assert.equal(rAsync.error.code, "TIMEOUT");

  const rSync = await runner.exec("to-sync", "while (true) {}", 60);
  assert.equal(rSync.ok, false);
  assert.equal(rSync.error.code, "TIMEOUT");

  // Subsequent call still works on same warm runner
  const rAfter = await runner.exec("to-after", "return 'still-alive';", 1000);
  assert.equal(rAfter.ok, true);
  assert.equal(rAfter.value, "still-alive");
});

test("cancel aborts active call and revokes pending IPC", async (t) => {
  let ipcStarted;
  const startedPromise = new Promise((r) => {
    ipcStarted = r;
  });
  const runner = new RunnerHarness(async () => {
    ipcStarted();
    await new Promise(() => {});
  });
  t.after(() => runner.close());
  await runner.ready();

  const execPromise = runner.exec(
    "cancel-1",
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
    5000,
  );
  await startedPromise;
  const callsBeforeCancel = runner.rpcCalls.length;
  runner.cancel("cancel-1", "turn cancelled");
  const res = await execPromise;
  assert.equal(res.ok, false);
  assert.equal(res.error.code, "CANCELLED");

  await new Promise((r) => setTimeout(r, 80));
  assert.equal(runner.rpcCalls.length, callsBeforeCancel);
});


test("host realm isolation: no host constructors, no prototype leakage, and constructor escape blocked", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.read") {
      return { path: msg.args.path, content: "ok" };
    }
    throw Object.assign(new Error("denied"), { code: "PERMISSION_DENIED", detail: { path: msg.args?.path } });
  });
  t.after(() => runner.close());
  await runner.ready();

  // Call 1: pollute exposed built-in prototypes and test constructor escape attempts
  const r1 = await runner.exec(
    "realm-1",
    `
      Array.prototype.w12Marker = "call1-arr";
      Uint8Array.prototype.w12Marker = "call1-u8";
      Error.prototype.w12Marker = "call1-err";
      AbortSignal.prototype.w12Marker = "call1-sig";

      function tryCall(fn) {
        try {
          return { ok: true, value: fn() };
        } catch (e) {
          return { ok: false, name: e.name, message: e.message };
        }
      }

      const readRes = await h.read("a.txt");
      let writeErr = null;
      try {
        await h.write("b.txt", "x");
      } catch (e) {
        writeErr = {
          isGuestError: e instanceof Error,
          code: e.code,
          detailPath: e.detail && e.detail.path,
          escape: tryCall(() => e.constructor.constructor("return process")()),
        };
      }

      const parsedPath = path.parse("src/main.rs");
      const urlObj = new URL("http://a/b?x=1");
      const buf = Buffer.from("aGVsbG8=", "base64");
      const sha256Hello = crypto.createHash("sha256").update("hello").digest("hex");
      const te = new TextEncoder();
      const td = new TextDecoder();
      const encoded = te.encode("hi");
      const cloned = structuredClone({ arr: [1, 2], buf: Buffer.from("ab") });

      return {
        hasBridge: "__harnessBridge" in globalThis,
        hasBuffer: typeof Buffer !== "undefined",
        hasURL: typeof URL !== "undefined",
        hasURLSearchParams: typeof URLSearchParams !== "undefined",
        hasPath: typeof path !== "undefined",
        hasCrypto: typeof crypto !== "undefined",
        hasTextEncoder: typeof TextEncoder !== "undefined",
        hasTextDecoder: typeof TextDecoder !== "undefined",
        hasStructuredClone: typeof structuredClone !== "undefined",
        hasAtob: typeof atob === "function",
        hasBtoa: typeof btoa === "function",
        hasProcess: typeof process !== "undefined",
        pathJoin: path.join("src", "main.rs"),
        pathPosixJoin: path.posix.join("src", "main.rs"),
        parsedPathIsGuestObj: parsedPath instanceof Object,
        bufRoundtrip: buf.toString("utf8"),
        bufIsBuffer: Buffer.isBuffer(buf) && buf instanceof Uint8Array,
        urlParamX: urlObj.searchParams.get("x"),
        sha256Hello,
        teRoundtrip: td.decode(encoded),
        b64Roundtrip: atob(btoa("hello")),
        clonedOk: cloned instanceof Object && Buffer.isBuffer(cloned.buf) && cloned.buf.toString("utf8") === "ab",
        hReadEscape: tryCall(() => h.read.constructor("return process")()),
        hWriteEscape: tryCall(() => h.write.constructor("return process")()),
        consoleEscape: tryCall(() => console.log.constructor("return process")()),
        timerEscape: tryCall(() => setTimeout.constructor("return process")()),
        signalEscape: tryCall(() => h.signal.constructor.constructor("return process")()),
        signalMethodEscape: tryCall(() => h.signal.addEventListener.constructor("return process")()),
        bufferEscape: tryCall(() => Buffer.from.constructor("return process")()),
        bufferProtoEscape: tryCall(() => buf.constructor.constructor("return process")()),
        pathEscape: tryCall(() => path.join.constructor("return process")()),
        cryptoEscape: tryCall(() => crypto.createHash.constructor("return process")()),
        urlEscape: tryCall(() => URL.constructor("return process")()),
        uspEscape: tryCall(() => urlObj.searchParams.get.constructor("return process")()),
        teEscape: tryCall(() => te.encode.constructor("return process")()),
        cloneEscape: tryCall(() => structuredClone.constructor("return process")()),
        atobEscape: tryCall(() => atob.constructor("return process")()),
        readResIsGuestObj: readRes instanceof Object,
        timerHandleType: typeof setTimeout(() => {}, 1000),
        writeErr,
      };
    `,
  );
  assert.equal(r1.ok, true, JSON.stringify(r1));
  assert.equal(r1.value.hasBridge, false);
  assert.equal(r1.value.hasBuffer, true);
  assert.equal(r1.value.hasURL, true);
  assert.equal(r1.value.hasURLSearchParams, true);
  assert.equal(r1.value.hasPath, true);
  assert.equal(r1.value.hasCrypto, true);
  assert.equal(r1.value.hasTextEncoder, true);
  assert.equal(r1.value.hasTextDecoder, true);
  assert.equal(r1.value.hasStructuredClone, true);
  assert.equal(r1.value.hasAtob, true);
  assert.equal(r1.value.hasBtoa, true);
  assert.equal(r1.value.hasProcess, false);
  assert.equal(r1.value.pathJoin, path.join("src", "main.rs"));
  assert.equal(r1.value.pathPosixJoin, "src/main.rs");
  assert.equal(r1.value.parsedPathIsGuestObj, true);
  assert.equal(r1.value.bufRoundtrip, "hello");
  assert.equal(r1.value.bufIsBuffer, true);
  assert.equal(r1.value.urlParamX, "1");
  assert.equal(r1.value.sha256Hello, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
  assert.equal(r1.value.teRoundtrip, "hi");
  assert.equal(r1.value.b64Roundtrip, "hello");
  assert.equal(r1.value.clonedOk, true);
  assert.equal(r1.value.bufferEscape.ok, false);
  assert.equal(r1.value.bufferProtoEscape.ok, false);
  assert.equal(r1.value.pathEscape.ok, false);
  assert.equal(r1.value.cryptoEscape.ok, false);
  assert.equal(r1.value.urlEscape.ok, false);
  assert.equal(r1.value.uspEscape.ok, false);
  assert.equal(r1.value.teEscape.ok, false);
  assert.equal(r1.value.cloneEscape.ok, false);
  assert.equal(r1.value.atobEscape.ok, false);
  assert.equal(r1.value.hReadEscape.ok, false);
  assert.equal(r1.value.hWriteEscape.ok, false);
  assert.equal(r1.value.consoleEscape.ok, false);
  assert.equal(r1.value.timerEscape.ok, false);
  assert.equal(r1.value.signalEscape.ok, false);
  assert.equal(r1.value.signalMethodEscape.ok, false);
  assert.equal(r1.value.readResIsGuestObj, true);
  assert.equal(r1.value.timerHandleType, "number");
  assert.equal(r1.value.writeErr.isGuestError, true);
  assert.equal(r1.value.writeErr.code, "PERMISSION_DENIED");
  assert.equal(r1.value.writeErr.detailPath, "b.txt");
  assert.equal(r1.value.writeErr.escape.ok, false);

  // Call 2: none of the prototype markers from Call 1 may survive
  const r2 = await runner.exec(
    "realm-2",
    `
      return {
        arr: Array.prototype.w12Marker === undefined,
        u8: Uint8Array.prototype.w12Marker === undefined,
        err: Error.prototype.w12Marker === undefined,
        sig: AbortSignal.prototype.w12Marker === undefined,
      };
    `,
  );
  assert.equal(r2.ok, true);
  assert.deepEqual(r2.value, { arr: true, u8: true, err: true, sig: true });
});

test("stdlib capabilities work and mutations to Buffer/path/URL/crypto do not leak across calls", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const c1 = await runner.exec(
    "stdlib-1",
    `
      Buffer.prototype.foo = 1;
      Buffer.customStatic = "leak";
      URL.prototype.foo = 2;
      URLSearchParams.prototype.foo = 3;
      TextEncoder.prototype.foo = 4;
      TextDecoder.prototype.foo = 5;
      path.foo = 6;
      path.posix.foo = 7;
      crypto.foo = 8;

      const u = new URL("https://example.com/a?k=1");
      u.searchParams.set("k", "2");
      u.searchParams.append("m", "3");
      const hmac = crypto.createHmac("sha256", "secret").update("msg").digest("hex");
      const randBytes = crypto.randomBytes(16);
      const uuid = crypto.randomUUID();

      const te = new TextEncoder();
      const dest = new Uint8Array(4);
      const into = te.encodeInto("abc", dest);
      const tdStream = new TextDecoder();
      const part1 = tdStream.decode(new Uint8Array([0xe4, 0xb8]), { stream: true });
      const part2 = tdStream.decode(new Uint8Array([0xad]));

      const cyclic = { a: 1, m: new Map([["x", new Set([1, 2])]]), d: new Date(1000) };
      cyclic.self = cyclic;
      const cloned = structuredClone(cyclic);

      const b = Buffer.concat([Buffer.from("hel"), Buffer.from("lo")]);

      return {
        bStr: b.toString("utf8"),
        bProtoFoo: b.foo,
        urlHref: u.href,
        urlFoo: u.foo,
        uspEntries: [...u.searchParams.entries()],
        hmacLen: hmac.length,
        randLen: randBytes.length,
        randIsBuf: Buffer.isBuffer(randBytes),
        uuidOk: /^[0-9a-f-]{36}$/.test(uuid),
        into,
        streamDecoded: part1 + part2,
        clonedOk: cloned.self === cloned && cloned.m.get("x").has(2) && cloned.d.getTime() === 1000,
        pathFoo: path.foo,
        cryptoFoo: crypto.foo,
      };
    `,
  );
  assert.equal(c1.ok, true, JSON.stringify(c1));
  assert.equal(c1.value.bStr, "hello");
  assert.equal(c1.value.bProtoFoo, 1);
  assert.equal(c1.value.urlHref, "https://example.com/a?k=2&m=3");
  assert.equal(c1.value.urlFoo, 2);
  assert.deepEqual(c1.value.uspEntries, [["k", "2"], ["m", "3"]]);
  assert.equal(c1.value.hmacLen, 64);
  assert.equal(c1.value.randLen, 16);
  assert.equal(c1.value.randIsBuf, true);
  assert.equal(c1.value.uuidOk, true);
  assert.deepEqual(c1.value.into, { read: 3, written: 3 });
  assert.equal(c1.value.streamDecoded, "中");
  assert.equal(c1.value.clonedOk, true);
  assert.equal(c1.value.pathFoo, 6);
  assert.equal(c1.value.cryptoFoo, 8);

  const c2 = await runner.exec(
    "stdlib-2",
    `
      return {
        bufProtoFoo: Buffer.prototype.foo === undefined,
        bufCustomStatic: Buffer.customStatic === undefined,
        bufInstanceFoo: Buffer.from("hi").foo === undefined,
        urlProtoFoo: URL.prototype.foo === undefined,
        uspProtoFoo: URLSearchParams.prototype.foo === undefined,
        teProtoFoo: TextEncoder.prototype.foo === undefined,
        tdProtoFoo: TextDecoder.prototype.foo === undefined,
        pathFoo: path.foo === undefined,
        pathPosixFoo: path.posix.foo === undefined,
        cryptoFoo: crypto.foo === undefined,
      };
    `,
  );
  assert.equal(c2.ok, true, JSON.stringify(c2));
  assert.deepEqual(c2.value, {
    bufProtoFoo: true,
    bufCustomStatic: true,
    bufInstanceFoo: true,
    urlProtoFoo: true,
    uspProtoFoo: true,
    teProtoFoo: true,
    tdProtoFoo: true,
    pathFoo: true,
    pathPosixFoo: true,
    cryptoFoo: true,
  });
});

test("unawaited in-flight RPCs are drained before exec_result and errors propagate", async (t) => {
  let mode = "ok";
  let completedWrite = false;
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.write") {
      if (mode === "hang") {
        await new Promise(() => {});
      }
      await new Promise((r) => setTimeout(r, 35));
      if (mode === "deny") {
        throw Object.assign(new Error("PERMISSION_DENIED: rejected"), {
          code: "PERMISSION_DENIED",
          detail: { path: msg.args.path },
        });
      }
      completedWrite = true;
      return { path: msg.args.path, ok: true };
    }
    return { ok: true };
  });
  t.after(() => runner.close());
  await runner.ready();

  // 1. Approved / succeeded unawaited h.write settles before exec_result
  mode = "ok";
  completedWrite = false;
  const rOk = await runner.exec("drain-ok", `h.write("a.txt", "x"); return "done";`, 1000);
  assert.equal(rOk.ok, true, JSON.stringify(rOk));
  assert.equal(rOk.value, "done");
  assert.equal(completedWrite, true);
  assert.equal(rOk.drained_rpcs?.length, 1);
  assert.equal(rOk.drained_rpcs?.[0]?.ok, true);

  // 2. Rejected unawaited h.write fails exec_result with RPC error
  mode = "deny";
  completedWrite = false;
  const rDeny = await runner.exec("drain-deny", `h.write("a.txt", "x"); return "done";`, 1000);
  assert.equal(rDeny.ok, false);
  assert.equal(rDeny.error.code, "PERMISSION_DENIED");
  assert.equal(rDeny.error.detail?.path, "a.txt");
  assert.equal(completedWrite, false);

  // 3. Hanging unawaited h.write hits overall timeout
  mode = "hang";
  const rTimeout = await runner.exec("drain-to", `h.write("a.txt", "x"); return "done";`, 80);
  assert.equal(rTimeout.ok, false);
  assert.equal(rTimeout.error.code, "TIMEOUT");
});
