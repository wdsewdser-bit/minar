import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { projectToolResult } from "../model_view.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const RUNNER_PATH = path.resolve(__dirname, "../runner.mjs");

class RunnerHarness {
  constructor(toolHandler = null, runnerPath = RUNNER_PATH) {
    this.toolHandler = toolHandler;
    this.rpcCalls = [];
    this.child = spawn(process.execPath, [runnerPath], {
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

test("h.browser is a thin JSON host callback without Node capability exposure", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    assert.equal(msg.tool, "h.browser");
    assert.deepEqual(msg.args, { steps: [{ action: "open", url: "about:blank" }] });
    return { completed: [{ step: 0 }], error: null };
  });
  t.after(() => runner.close());
  await runner.ready();
  const result = await runner.exec("browser", 'return await h.browser([{action:"open",url:"about:blank"}]);');
  assert.equal(result.ok, true);
  assert.deepEqual(result.value, { completed: [{ step: 0 }], error: null });
});

test("h.daemon_start forwards persist and preserves existing options", async (t) => {
  const runner = new RunnerHarness(() => ({ state: "running" }));
  t.after(() => runner.close());
  await runner.ready();
  const result = await runner.exec(
    "daemon-options",
    `
    await h.daemon_start("persistent", "serve", {
      cwd: "site", shell: "sh", max_log_lines: 40, port: 5000, persist: true,
    });
    await h.daemon_start("temporary", "serve", { persist: false });
    return await h.daemon_start("default", "serve");
  `,
  );
  assert.equal(result.ok, true);
  assert.deepEqual(result.value, { state: "running" });
  assert.deepEqual(
    runner.rpcCalls.map(({ tool, args }) => [tool, args]),
    [
      [
        "h.daemon_start",
        {
          id: "persistent",
          cmd: "serve",
          cwd: "site",
          shell: "sh",
          max_log_lines: 40,
          port: 5000,
          persist: true,
        },
      ],
      ["h.daemon_start", { id: "temporary", cmd: "serve", persist: false }],
      ["h.daemon_start", { id: "default", cmd: "serve" }],
    ],
  );
});

test("a runner whose worker cannot load says why and never reports ready", async (t) => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), "run-code-runner-"));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  await fs.copyFile(RUNNER_PATH, path.join(dir, "runner.mjs"));
  await fs.writeFile(path.join(dir, "sandbox_worker.mjs"), 'throw new Error("broken install");');
  const runner = new RunnerHarness(null, path.join(dir, "runner.mjs"));
  const closed = once(runner.child, "close");
  await assert.rejects(runner.ready(), /runner exited early: 1/);
  await closed;
  assert.match(runner.stderr, /sandbox worker did not start: broken install/);
});

test("calls share one warm worker until one of them is cut short", async (t) => {
  const runner = new RunnerHarness(() => "text");
  t.after(() => runner.close());
  await runner.ready();
  // The id of a host call names the worker that made it: req_<worker>_<call>.
  const workerOf = async (callId, code, timeoutMs) => {
    await runner.exec(callId, code, timeoutMs);
    return runner.rpcCalls.at(-1).req_id.split("_")[1];
  };
  const first = await workerOf("first", 'await h.read("a.txt");');
  assert.equal(await workerOf("second", 'await h.read("a.txt");'), first);
  assert.equal(await workerOf("endless", 'await h.read("a.txt"); while (true) {}', 200), first);
  assert.notEqual(await workerOf("after", 'await h.read("a.txt");'), first);
});

test("large multibyte return is explicitly truncated before host transit", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();
  const result = await runner.exec("large-return", "return '中'.repeat(100000);");
  assert.equal(result.ok, true);
  assert.equal(result.value.truncated, true);
  assert.equal(result.value.original_bytes, 300002);
  assert.equal((await runner.exec("small-return", "return 'ok';")).value, "ok");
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

test("only a rejected h.grep regex gets the String.raw hint; retry remains explicit", async (t) => {
  const parseError = "invalid regex pattern 'foo(': regex parse error:\n    foo(\nerror: unclosed group";
  const runner = new RunnerHarness(({ call_id, args }) => {
    if (args.pattern === String.raw`foo\(`) return { returned_count: 1 };
    const message =
      call_id === "empty"
        ? "grep pattern must be non-empty"
        : call_id === "size"
          ? "invalid regex pattern 'foo': Compiled regex exceeds size limit"
          : parseError;
    throw Object.assign(new Error(message), {
      code: call_id === "denied" ? "PERMISSION_DENIED" : "INVALID_ARGUMENT",
      detail: { line: 1 },
    });
  });
  t.after(() => runner.close());
  await runner.ready();
  const code = String.raw`await h.grep("foo\(");`;
  const rejected = await runner.exec("syntax", code);
  assert.equal(rejected.ok, false);
  assert.equal(rejected.error.code, "INVALID_ARGUMENT");
  assert.deepEqual(rejected.error.detail, { line: 1 });
  assert.ok(rejected.error.message.startsWith(parseError + "\n"));
  const example = "await h.grep(String.raw`foo\\(`)";
  assert.ok(rejected.error.message.includes(example));
  assert.deepEqual(
    runner.rpcCalls.map((c) => c.args.pattern),
    ["foo("],
  );
  const retry = await runner.exec("retry", "return " + example);
  assert.equal(retry.ok, true);
  assert.deepEqual(retry.value, { returned_count: 1 });
  for (const [id, script] of [
    ["empty", "await h.grep('')"],
    ["size", code],
    ["denied", code],
    ["other", "await h.glob('foo(')"],
  ]) {
    const res = await runner.exec(id, script);
    assert.equal(res.ok, false);
    assert.ok(!res.error.message.includes("String.raw"), id);
  }
  assert.equal(runner.rpcCalls.length, 6);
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

test("an error names the line of the script, without the frames of the runner", async (t) => {
  const runner = new RunnerHarness(async () => {
    throw Object.assign(new Error("no such file"), { code: "NOT_FOUND" });
  });
  t.after(() => runner.close());
  await runner.ready();

  const thrown = await runner.exec("thrown", 'const f = () => {\n  throw new Error("boom\\n    at home");\n};\nf();');
  assert.equal(thrown.error.message, "boom\n    at home");
  assert.equal(thrown.error.stack, "at f (run_code.mjs:2:9)\nat run_code.mjs:4:1");

  const syntax = await runner.exec("syntax", "const a = 1;\nconst b = ;\nreturn a;");
  assert.equal(syntax.error.code, "SYNTAX_ERROR");
  assert.equal(syntax.error.stack, "run_code.mjs:2\nconst b = ;\n          ^");

  const refused = await runner.exec("refused", 'const path = "a.txt";\nawait h.read(path);');
  assert.equal(refused.error.code, "NOT_FOUND");
  assert.equal(refused.error.stack, "at run_code.mjs:2:9");

  // A printed error keeps its text as well, even where that looks like a frame.
  const printed = await runner.exec("printed", 'console.log(new Error("boom\\n    at home"));');
  assert.deepEqual(printed.logs, ["Error: boom\n    at home\n    at run_code.mjs:1:13"]);
});

test("timers that never ran are reported when the script has no other output", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const lost = await runner.exec("lost", 'setTimeout(() => console.log("late"), 1000);');
  assert.equal(lost.ok, true);
  assert.equal(lost.revoked_late_timers, 1);
  assert.equal(lost.warnings.length, 1);
  assert.match(lost.warnings[0], /1 timer\(s\) .*never ran.*await/);

  const race = "Promise.race([Promise.resolve(7), new Promise((r) => setTimeout(r, 1000))])";
  const raced = await runner.exec("raced", `return await ${race};`);
  assert.deepEqual([raced.value, raced.revoked_late_timers, raced.warnings], [7, 1, undefined]);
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
  assert.deepEqual(c1.value.uspEntries, [
    ["k", "2"],
    ["m", "3"],
  ]);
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

test("Buffer.write avoids partial UTF-8 and UTF-16LE writes and Buffer.from(typedArray) truncates elements", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  // Compute native Node expectations
  const natB1 = Buffer.alloc(2);
  const natW1 = natB1.write("中");
  const natB2 = Buffer.alloc(3);
  const natW2 = natB2.write("中a", 0, "utf16le");
  const natB3 = Buffer.alloc(3);
  const natW3 = natB3.write("a中", "utf16le");
  const natB4 = Buffer.alloc(5);
  const natW4 = natB4.write("a中b", "utf8");
  const natU16 = Buffer.from(new Uint16Array([0x1234, 0x5678]));
  const natU16Buf = Buffer.from(new Uint16Array([0x1234, 0x5678]).buffer);
  const natI32 = Buffer.from(new Int32Array([-1, 0x102]));
  const natF32 = Buffer.from(new Float32Array([1.5, 2.5]));

  const res = await runner.exec(
    "buf-semantics",
    `
      const b1 = Buffer.alloc(2);
      const w1 = b1.write("中");

      const b2 = Buffer.alloc(3);
      const w2 = b2.write("中a", 0, "utf16le");

      const b3 = Buffer.alloc(3);
      const w3 = b3.write("a中", "utf16le");

      const b4 = Buffer.alloc(5);
      const w4 = b4.write("a中b", "utf8");

      const u16 = Buffer.from(new Uint16Array([0x1234, 0x5678]));
      const u16Buf = Buffer.from(new Uint16Array([0x1234, 0x5678]).buffer);
      const i32 = Buffer.from(new Int32Array([-1, 0x102]));
      const f32 = Buffer.from(new Float32Array([1.5, 2.5]));

      return {
        w1, b1Hex: b1.toString("hex"),
        w2, b2Hex: b2.toString("hex"),
        w3, b3Hex: b3.toString("hex"),
        w4, b4Hex: b4.toString("hex"),
        u16Hex: u16.toString("hex"),
        u16BufHex: u16Buf.toString("hex"),
        i32Hex: i32.toString("hex"),
        f32Hex: f32.toString("hex"),
      };
    `,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.deepEqual(res.value, {
    w1: natW1,
    b1Hex: natB1.toString("hex"),
    w2: natW2,
    b2Hex: natB2.toString("hex"),
    w3: natW3,
    b3Hex: natB3.toString("hex"),
    w4: natW4,
    b4Hex: natB4.toString("hex"),
    u16Hex: natU16.toString("hex"),
    u16BufHex: natU16Buf.toString("hex"),
    i32Hex: natI32.toString("hex"),
    f32Hex: natF32.toString("hex"),
  });
  assert.equal(res.value.w1, 0);
  assert.equal(res.value.b1Hex, "0000");
  assert.equal(res.value.u16Hex, "3478");
});

test("structuredClone preserves shared ArrayBuffer views, clones class instances, and supports transfer", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  // Native Node check for class instance + shared views + transfer
  class NativeFoo {
    constructor() {
      this.a = 1;
      this.b = "x";
    }
    method() {
      return 42;
    }
  }
  const natFoo = structuredClone(new NativeFoo());

  const res = await runner.exec(
    "sc-semantics",
    `
      // 1. Shared ArrayBuffer across multiple views
      const ab = new ArrayBuffer(8);
      const v1 = new Uint8Array(ab, 0, 4);
      const v2 = new Uint16Array(ab, 4, 2);
      const bufView = Buffer.from(ab, 2, 4);
      v1[0] = 7;
      v2[0] = 0x1234;
      const clonedViews = structuredClone({ v1, v2, bufView });
      clonedViews.v1[2] = 0xab;
      const viewsShared =
        clonedViews.v1.buffer === clonedViews.v2.buffer &&
        clonedViews.v1.buffer === clonedViews.bufView.buffer &&
        clonedViews.v1.buffer !== ab &&
        clonedViews.v2.byteOffset === 4 &&
        clonedViews.v2[0] === 0x1234 &&
        clonedViews.bufView[0] === 0xab &&
        Buffer.isBuffer(clonedViews.bufView);

      // 2. Class instance clones to plain Object with own enumerable properties
      class Foo {
        constructor() {
          this.a = 1;
          this.b = "x";
        }
        method() { return 42; }
      }
      const inst = new Foo();
      Object.defineProperty(inst, "hidden", { value: 99, enumerable: false });
      const fooClone = structuredClone(inst);

      // 3. options.transfer detaches source ArrayBuffer and keeps guest realm isolation
      const abT = new ArrayBuffer(4);
      new Uint8Array(abT).set([10, 20, 30, 40]);
      const viewT = new Uint8Array(abT, 1, 2);
      const clonedT = structuredClone({ abT, viewT }, { transfer: [abT] });
      let escapeBlocked = false;
      try {
        clonedT.abT.constructor.constructor("return process")();
      } catch {
        escapeBlocked = true;
      }

      // 4. Invalid transfer list (non-ArrayBuffer / duplicate) throws DataCloneError
      let nonAbErr = null;
      try {
        const u = new Uint8Array(4);
        structuredClone(u, { transfer: [u] });
      } catch (e) {
        nonAbErr = e.name;
      }
      let dupErr = null;
      try {
        const abDup = new ArrayBuffer(4);
        structuredClone(abDup, { transfer: [abDup, abDup] });
      } catch (e) {
        dupErr = e.name;
      }

      return {
        viewsShared,
        fooCloneKeys: Object.keys(fooClone),
        fooCloneVals: { a: fooClone.a, b: fooClone.b },
        fooCloneIsPlain: Object.getPrototypeOf(fooClone) === Object.prototype,
        abTDetached: abT.detached,
        abTByteLen: abT.byteLength,
        clonedTIsGuestAB: clonedT.abT instanceof ArrayBuffer,
        clonedTBytes: [...new Uint8Array(clonedT.abT)],
        clonedViewTBytes: [...clonedT.viewT],
        clonedViewSharesBuf: clonedT.viewT.buffer === clonedT.abT,
        escapeBlocked,
        nonAbErr,
        dupErr,
      };
    `,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.equal(res.value.viewsShared, true);
  assert.deepEqual(res.value.fooCloneKeys, Object.keys(natFoo));
  assert.deepEqual(res.value.fooCloneVals, { a: natFoo.a, b: natFoo.b });
  assert.equal(res.value.fooCloneIsPlain, Object.getPrototypeOf(natFoo) === Object.prototype);
  assert.equal(res.value.abTDetached, true);
  assert.equal(res.value.abTByteLen, 0);
  assert.equal(res.value.clonedTIsGuestAB, true);
  assert.deepEqual(res.value.clonedTBytes, [10, 20, 30, 40]);
  assert.deepEqual(res.value.clonedViewTBytes, [20, 30]);
  assert.equal(res.value.clonedViewSharesBuf, true);
  assert.equal(res.value.escapeBlocked, true);
  assert.equal(res.value.nonAbErr, "DataCloneError");
  assert.equal(res.value.dupErr, "DataCloneError");
});

test("crypto.getRandomValues and crypto.subtle.digest match native Node semantics", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  // Compute native Node subtle.digest expectations
  const input = new TextEncoder().encode("hello");
  const natSha1 = Buffer.from(await globalThis.crypto.subtle.digest("SHA-1", input)).toString("hex");
  const natSha256 = Buffer.from(await globalThis.crypto.subtle.digest("SHA-256", input)).toString("hex");
  const natSha384 = Buffer.from(await globalThis.crypto.subtle.digest("SHA-384", input)).toString("hex");
  const natSha512 = Buffer.from(await globalThis.crypto.subtle.digest("SHA-512", input)).toString("hex");

  const res = await runner.exec(
    "crypto-web",
    `
      // 1. getRandomValues fills integer TypedArray in-place and returns same reference
      const u16 = new Uint16Array(16);
      const retU16 = crypto.getRandomValues(u16);
      const i32 = new Int32Array(8);
      const retI32 = crypto.getRandomValues(i32);

      // 2. > 65536 bytes throws QuotaExceededError
      let quotaErr = null;
      try {
        crypto.getRandomValues(new Uint8Array(65537));
      } catch (e) {
        quotaErr = { name: e.name, code: e.code };
      }

      // 3. Float32Array throws TypeMismatchError
      let floatErr = null;
      try {
        crypto.getRandomValues(new Float32Array(4));
      } catch (e) {
        floatErr = e.name;
      }

      // 4. crypto.subtle.digest supports SHA-1, SHA-256, SHA-384, SHA-512 and returns guest ArrayBuffer
      const data = new TextEncoder().encode("hello");
      const d1 = await crypto.subtle.digest("SHA-1", data);
      const d256 = await crypto.subtle.digest({ name: "sha-256" }, data);
      const d384 = await crypto.subtle.digest("SHA-384", data);
      const d512 = await crypto.subtle.digest("SHA-512", data);

      let digestEscapeBlocked = false;
      try {
        d256.constructor.constructor("return process")();
      } catch {
        digestEscapeBlocked = true;
      }

      // 5. Unsupported algorithm and unsupported subtle methods fail clearly
      let badAlgErr = null;
      try {
        await crypto.subtle.digest("MD5", data);
      } catch (e) {
        badAlgErr = { name: e.name, message: e.message };
      }

      let unsupportedMethodErr = null;
      try {
        await crypto.subtle.encrypt({}, {}, data);
      } catch (e) {
        unsupportedMethodErr = { name: e.name, code: e.code, message: e.message };
      }

      return {
        sameU16: retU16 === u16,
        sameI32: retI32 === i32,
        u16NonZero: u16.some((x) => x !== 0),
        quotaErr,
        floatErr,
        d1IsAB: d1 instanceof ArrayBuffer,
        d256IsAB: d256 instanceof ArrayBuffer,
        sha1Hex: Buffer.from(d1).toString("hex"),
        sha256Hex: Buffer.from(d256).toString("hex"),
        sha384Hex: Buffer.from(d384).toString("hex"),
        sha512Hex: Buffer.from(d512).toString("hex"),
        digestEscapeBlocked,
        badAlgErr,
        unsupportedMethodErr,
      };
    `,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.equal(res.value.sameU16, true);
  assert.equal(res.value.sameI32, true);
  assert.equal(res.value.u16NonZero, true);
  assert.deepEqual(res.value.quotaErr, { name: "QuotaExceededError", code: 22 });
  assert.equal(res.value.floatErr, "TypeMismatchError");
  assert.equal(res.value.d1IsAB, true);
  assert.equal(res.value.d256IsAB, true);
  assert.equal(res.value.sha1Hex, natSha1);
  assert.equal(res.value.sha256Hex, natSha256);
  assert.equal(res.value.sha384Hex, natSha384);
  assert.equal(res.value.sha512Hex, natSha512);
  assert.equal(res.value.digestEscapeBlocked, true);
  assert.equal(res.value.badAlgErr.name, "NotSupportedError");
  assert.equal(res.value.unsupportedMethodErr.code, "CAPABILITY_UNSUPPORTED");
  assert.match(res.value.unsupportedMethodErr.message, /not supported/i);
});

// === P0b: PTC default display deduplication (B01-B08) ===

function makeReadFixture(overrides = {}) {
  return {
    path: "sample.rs",
    start_line: 3,
    end_line: 6,
    total_lines: 8,
    content: "first\r\n\r\n  中文: value\nlast",
    rev_short: "12345678",
    numbered_content: "3: first\n4: \n5:   中文: value\n6: last",
    ...overrides,
  };
}

function makeBashFixture(overrides = {}) {
  return {
    job_id: "test-job",
    status: "succeeded",
    exit_code: 0,
    compressed: false,
    timed_out: false,
    cancelled: false,
    stdout_truncated: false,
    stderr_truncated: false,
    stdout_lossy: false,
    stderr_lossy: false,
    cleanup_incomplete: false,
    stdout: "build complete\r\n",
    stderr: "lint notice\n",
    output: "build complete\nlint notice",
    output_ref: { blake3: "0f", rev_short: "0f", bytes: 26, media_type: "text/plain; charset=utf-8" },
    ...overrides,
  };
}

test("P0b B01-B06: JS semantics preserved while console.log and return (including nested) deduplicate", async () => {
  const readFix = makeReadFixture();
  const bashFix = makeBashFixture({
    warnings: ["first warning", "second warning"],
    output: "build complete\nlint notice\n[warning: first warning]\n[warning: second warning]",
  });

  const runner = new RunnerHarness(async (rpc) => {
    if (rpc.tool === "h.read") return structuredClone(readFix);
    if (rpc.tool === "h.bash") return structuredClone(bashFix);
    throw new Error("unexpected tool " + rpc.tool);
  });

  try {
    const b01 = await runner.exec(
      "p0b-b01-b02",
      `
      const r = await h.read("sample.rs");
      const b = await h.bash("echo ok");
      const readKeys = Object.keys(r);
      const bashKeys = Object.keys(b);
      const readDesc = Object.getOwnPropertyDescriptor(r, "content");
      const bashDesc = Object.getOwnPropertyDescriptor(b, "stdout");
      const explicitJson = JSON.stringify(r);
      const spreadRead = { ...r };
      const spreadBash = { ...b };
      return {
        b01Arr: [b.stdout, b.stderr, b.output],
        readContent: r.content,
        readKeys,
        bashKeys,
        readDescEnum: readDesc.enumerable,
        bashDescEnum: bashDesc.enumerable,
        explicitJson,
        spreadRead,
        spreadBash,
      };
    `,
    );
    assert.equal(b01.ok, true, JSON.stringify(b01));
    assert.deepEqual(b01.value.b01Arr, [bashFix.stdout, bashFix.stderr, bashFix.output]);
    assert.equal(b01.value.readContent, readFix.content);
    assert.ok(b01.value.readKeys.includes("content"));
    assert.ok(b01.value.bashKeys.includes("stdout"));
    assert.ok(b01.value.bashKeys.includes("stderr"));
    assert.equal(b01.value.readDescEnum, true);
    assert.equal(b01.value.bashDescEnum, true);
    assert.deepEqual(JSON.parse(b01.value.explicitJson), readFix);
    assert.deepEqual(b01.value.spreadRead, readFix);
    assert.deepEqual(b01.value.spreadBash, bashFix);

    const b03 = await runner.exec("p0b-b03", `return await h.read("sample.rs");`);
    assert.equal(b03.ok, true);
    assert.equal("content" in b03.value, false);
    assert.equal(b03.value.numbered_content, readFix.numbered_content);
    assert.equal(b03.value.rev_short, readFix.rev_short);

    const b04 = await runner.exec(
      "p0b-b04",
      `
      const r = await h.read("sample.rs");
      const b = await h.bash("echo ok");
      if (typeof r.content !== "string" || typeof b.stdout !== "string") {
        throw new Error("mutated original object");
      }
      return { a: [{ r: b }], read: r };
    `,
    );
    assert.equal(b04.ok, true);
    assert.equal("stdout" in b04.value.a[0].r, false);
    assert.equal("stderr" in b04.value.a[0].r, false);
    assert.equal(b04.value.a[0].r.output, bashFix.output);
    assert.equal("content" in b04.value.read, false);
    assert.equal(b04.value.read.numbered_content, readFix.numbered_content);

    const b05 = await runner.exec(
      "p0b-b05",
      `
      const r = await h.read("sample.rs");
      const b = await h.bash("echo ok");
      console.log(r);
      console.log({ r: b });
      console.log(b.stdout);
      return "ok";
    `,
    );
    assert.equal(b05.ok, true);
    assert.equal(b05.logs.length, 3);
    const log0 = JSON.parse(b05.logs[0]);
    assert.equal("content" in log0, false);
    assert.equal(log0.numbered_content, readFix.numbered_content);
    const log1 = JSON.parse(b05.logs[1]);
    assert.equal("stdout" in log1.r, false);
    assert.equal("stderr" in log1.r, false);
    assert.equal(log1.r.output, bashFix.output);
    assert.equal(b05.logs[2], bashFix.stdout);

    const b06 = await runner.exec(
      "p0b-b06",
      `
      const r = await h.read("sample.rs");
      return JSON.stringify(r);
    `,
    );
    assert.equal(b06.ok, true);
    assert.deepEqual(JSON.parse(b06.value), readFix);
  } finally {
    await runner.close();
  }
});

test("P0b B07-B08: isolation across calls, concurrent RPCs, fail-open on failures/mutations, and error semantics", async () => {
  const readFix = makeReadFixture();
  const bashFailed = makeBashFixture({ status: "failed", exit_code: 1, output: "err summary" });
  const bashTimedOut = makeBashFixture({ status: "timed_out", timed_out: true });
  const bashCancelled = makeBashFixture({ status: "cancelled", cancelled: true });
  const bashTruncated = makeBashFixture({ stdout_truncated: true });
  const bashLossy = makeBashFixture({ stderr_lossy: true });
  const bashCompressed = makeBashFixture({ compressed: true, output: "build [folded]" });

  let callCount = 0;
  const runner = new RunnerHarness(async (rpc) => {
    callCount += 1;
    if (rpc.tool === "h.read") {
      if (rpc.args.path === "outline.rs") {
        return makeReadFixture({
          path: "outline.rs",
          content: "",
          numbered_content: "1: fn a()",
          start_line: 1,
          end_line: 1,
        });
      }
      return makeReadFixture({ path: rpc.args.path || "sample.rs" });
    }
    if (rpc.tool === "h.bash") {
      const cmd = rpc.args.cmd;
      if (cmd === "fail") return bashFailed;
      if (cmd === "timeout") return bashTimedOut;
      if (cmd === "cancel") return bashCancelled;
      if (cmd === "trunc") return bashTruncated;
      if (cmd === "lossy") return bashLossy;
      if (cmd === "comp") return bashCompressed;
      if (cmd === "err") {
        throw Object.assign(new Error("command denied"), { code: "PERMISSION_DENIED" });
      }
      return makeBashFixture({ job_id: "job-" + callCount });
    }
    throw new Error("unexpected");
  });

  try {
    const b07a = await runner.exec(
      "p0b-b07a",
      `
      const [r1, r2, b1, b2] = await Promise.all([
        h.read("a.rs"),
        h.read("b.rs"),
        h.bash("ok1"),
        h.bash("ok2"),
      ]);
      return { r1, r2, b1, b2 };
    `,
    );
    assert.equal(b07a.ok, true);
    assert.equal(b07a.value.r1.path, "a.rs");
    assert.equal(b07a.value.r2.path, "b.rs");
    assert.equal("content" in b07a.value.r1, false);
    assert.equal("content" in b07a.value.r2, false);
    assert.equal("stdout" in b07a.value.b1, false);
    assert.equal("stdout" in b07a.value.b2, false);

    const b07b = await runner.exec(
      "p0b-b07b",
      "const fakeRead = " +
        JSON.stringify(readFix) +
        ";\n" +
        "const realRead = await h.read('c.rs');\n" +
        "return { fakeRead, realRead };",
    );
    assert.equal(b07b.ok, true);
    assert.equal(b07b.value.fakeRead.content, readFix.content);
    assert.equal("content" in b07b.value.realRead, false);

    const b08 = await runner.exec(
      "p0b-b08-failopen",
      `
      const outline = await h.read("outline.rs");
      const failed = await h.bash("fail");
      const timedOut = await h.bash("timeout");
      const cancelled = await h.bash("cancel");
      const trunc = await h.bash("trunc");
      const lossy = await h.bash("lossy");
      const comp = await h.bash("comp");
      return { outline, failed, timedOut, cancelled, trunc, lossy, comp };
    `,
    );
    assert.equal(b08.ok, true);
    assert.equal(b08.value.outline.content, "");
    const keys = (k) => Object.keys(b08.value[k]).filter((key) => !["job_id", "status", "exit_code"].includes(key));
    assert.deepEqual(keys("failed"), ["stdout", "stderr"]);
    assert.deepEqual(keys("timedOut"), ["timed_out", "stdout", "stderr"]);
    assert.deepEqual(keys("cancelled"), ["cancelled", "stdout", "stderr"]);
    assert.deepEqual(keys("trunc"), ["stdout_truncated", "output"]);
    assert.deepEqual(keys("lossy"), ["stderr_lossy", "output"]);
    assert.deepEqual(keys("comp"), ["compressed", "stdout", "stderr", "output"]);

    const mutated = await runner.exec(
      "p0b-mutated",
      `
      const rMod = await h.read("sample.rs");
      rMod.content = "MODIFIED BY SCRIPT";
      const bMod = await h.bash("ok");
      bMod.stdout = "MODIFIED STDOUT";
      const rExtra = await h.read("sample.rs");
      rExtra.userNote = "keep-me";
      console.log(rMod);
      console.log(rExtra);
      return { rMod, bMod, rExtra };
    `,
    );
    assert.equal(mutated.ok, true);
    assert.equal(mutated.value.rMod.content, "MODIFIED BY SCRIPT");
    assert.equal(mutated.value.bMod.stdout, "MODIFIED STDOUT");
    assert.equal("content" in mutated.value.rExtra, false);
    assert.equal(mutated.value.rExtra.userNote, "keep-me");
    assert.equal(JSON.parse(mutated.logs[0]).content, "MODIFIED BY SCRIPT");
    assert.equal("content" in JSON.parse(mutated.logs[1]), false);
    assert.equal(JSON.parse(mutated.logs[1]).userNote, "keep-me");

    const circ = await runner.exec(
      "p0b-circular",
      `
      const r = await h.read("sample.rs");
      r.self = r;
      console.log(r);
      return r;
    `,
    );
    assert.equal(circ.ok, false);
    assert.equal(circ.error.code, "SERIALIZATION_ERROR");
    assert.equal(circ.logs[0], "[object Object]");

    const customToJson = await runner.exec(
      "p0b-tojson",
      `
      const r = await h.read("sample.rs");
      r.toJSON = () => ({ custom: r.content });
      console.log(r);
      return r;
    `,
    );
    assert.equal(customToJson.ok, true);
    assert.deepEqual(customToJson.value, { custom: readFix.content });
    assert.deepEqual(JSON.parse(customToJson.logs[0]), { custom: readFix.content });

    const rpcErr = await runner.exec("p0b-rpc-err", `await h.bash("err");`);
    assert.equal(rpcErr.ok, false);
    assert.equal(rpcErr.error.code, "PERMISSION_DENIED");
  } finally {
    await runner.close();
  }
});

test("P0b projection edge cases: status/null/empty/array/crlf parity with Rust model_view", () => {
  assert.equal(projectToolResult("h.read", null), null);
  assert.deepEqual(projectToolResult("h.read", [1, 2]), [1, 2]);
  assert.equal(projectToolResult("h.grep", makeReadFixture()).content, makeReadFixture().content);

  const bareCr = makeReadFixture({ content: "first\n\n  中文: value\nlast\r" });
  assert.equal(projectToolResult("h.read", bareCr).content, bareCr.content);

  const symbols = {
    content: "",
    numbered_content: "3: fn a() {\n9: fn b() {",
    outline: [
      { line: 3, text: "fn a() {" },
      { line: 9, text: "fn b() {" },
    ],
  };
  const kept = (overrides) => {
    const view = projectToolResult("h.read", makeReadFixture({ blake3: `12345678${"0".repeat(56)}`, ...overrides }));
    return ["content", "outline", "blake3"].filter((key) => key in view);
  };
  assert.deepEqual(kept({}), []);
  assert.deepEqual(kept(symbols), ["content"]);
  assert.deepEqual(kept({ ...symbols, outline: symbols.outline.slice(1) }), ["content", "outline"]);
  assert.deepEqual(kept({ blake3: "0".repeat(64) }), ["blake3"]);

  const nullWarnings = makeBashFixture({ warnings: null });
  assert.equal(typeof projectToolResult("h.bash", nullWarnings).stdout, "string");

  const emptyCombined = makeBashFixture({ stdout: "\r\n", stderr: "\n", output: "" });
  assert.equal(typeof projectToolResult("h.bash", emptyCombined).stdout, "string");
});

test("B1: 500 logs followed by console.error records dropped_log_calls and dropped_error_calls", async () => {
  const runner = new RunnerHarness();
  try {
    const res = await runner.exec(
      "b1-line-budget",
      `for (let i = 0; i < 500; i++) console.log("L" + i);
       console.log("DROPPED_LOG");
       console.error("TAIL_ERROR");
       return "done";`,
    );
    assert.equal(res.ok, true);
    assert.equal(res.value, "done");
    assert.equal(res.logs.length, 500);
    assert.equal(res.logs_truncated, true);
    assert.equal(res.dropped_log_calls, 2);
    assert.equal(res.dropped_error_calls, 1);
  } finally {
    await runner.close();
  }
});

test("B1: single oversized log followed by console.error records dropped counts", async () => {
  const runner = new RunnerHarness();
  try {
    const res = await runner.exec(
      "b1-char-budget",
      `console.log("x".repeat(256 * 1024 + 1));
       console.error("TAIL_ERROR");
       return "done";`,
    );
    assert.equal(res.ok, true);
    assert.equal(res.value, "done");
    assert.equal(res.logs.length, 1);
    assert.equal(res.logs_truncated, true);
    assert.equal(res.dropped_log_calls, 1);
    assert.equal(res.dropped_error_calls, 1);
  } finally {
    await runner.close();
  }
});

test("B1: no dropped logs omits truncation fields from exec_result", async () => {
  const runner = new RunnerHarness();
  try {
    const res = await runner.exec(
      "b1-no-drop",
      `console.log("hello");
       console.error("warn-or-err");
       return 42;`,
    );
    assert.equal(res.ok, true);
    assert.equal(res.value, 42);
    assert.deepEqual(res.logs, ["hello", "[error] warn-or-err"]);
    assert.equal("logs_truncated" in res, false);
    assert.equal("dropped_log_calls" in res, false);
    assert.equal("dropped_error_calls" in res, false);
  } finally {
    await runner.close();
  }
});

test("h.sh delegates to h.bash once, keeps failure and both streams, rejects nested detach", async (t) => {
  const runner = new RunnerHarness(async () => ({
    status: "failed",
    exit_code: 7,
    stdout: "out\n",
    stderr: "err\n",
    output: "out\nerr",
  }));
  t.after(() => runner.close());
  await runner.ready();
  const r = await runner.exec("sh-short", "return h.sh('check | tail', {cwd:'src', timeout_ms:750, pipefail:true});");
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.deepEqual(r.value, { status: "failed", exit_code: 7, stdout: "out\n", stderr: "err\n" });
  const rejected = await runner.exec("sh-detach", "return h.sh('check', {background:true});");
  assert.equal(rejected.error.code, "INVALID_ARGUMENT");
  assert.deepEqual(
    runner.rpcCalls.map(({ tool, args }) => [tool, args]),
    [["h.bash", { cmd: "check | tail", cwd: "src", timeout_ms: 750, pipefail: true }]],
  );
});

test("h.read_many sends one ordered workspace-read RPC with a shared result", async (t) => {
  const runner = new RunnerHarness(async () => [{ content: "a" }, { content: "b" }]);
  t.after(() => runner.close());
  await runner.ready();
  const r = await runner.exec(
    "grouped",
    "return (await h.read_many(['a',{path:'b',start:2,end:3}])).map(x=>x.content);",
  );
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.deepEqual(r.value, ["a", "b"]);
  const empty = await runner.exec("empty", "return h.read_many([]);");
  assert.equal(empty.error.code, "INVALID_ARGUMENT");
  assert.deepEqual(
    runner.rpcCalls.map(({ tool, args }) => [tool, args]),
    [["h.read_many", { reads: [{ path: "a" }, { path: "b", start: 2, end: 3 }] }]],
  );
});

test("h.read passes force and fresh on, so a script can get a large file whole", async (t) => {
  const runner = new RunnerHarness(async () => ({ content: "all" }));
  t.after(() => runner.close());
  await runner.ready();
  const r = await runner.exec(
    "whole",
    "await h.read('a', { force: true }); await h.read('a', { force_full: true, start: 2 }); await h.read('a', { fresh: true }); return (await h.read('a')).content;",
  );
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.deepEqual(
    runner.rpcCalls.map(({ args }) => args),
    [{ path: "a", force: true }, { path: "a", start: 2, force: true }, { path: "a", fresh: true }, { path: "a" }],
  );
});

test("queueMicrotask throw is isolated and warm worker survives for subsequent execs", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const r1 = await runner.exec(
    "microtask-throw-1",
    `
      queueMicrotask(() => {
        throw new Error("boom in microtask");
      });
      await new Promise((r) => setTimeout(r, 10));
      return "survived-after-await";
    `,
    2000,
  );
  assert.equal(r1.ok, true, JSON.stringify(r1));
  assert.equal(r1.value, "survived-after-await");

  const r2 = await runner.exec(
    "microtask-throw-2",
    `
      queueMicrotask(() => {
        throw new TypeError("boom on immediate return");
      });
      return "survived-immediate";
    `,
    2000,
  );
  assert.equal(r2.ok, true, JSON.stringify(r2));
  assert.equal(r2.value, "survived-immediate");

  const r3 = await runner.exec("microtask-after", "return 42;", 2000);
  assert.equal(r3.ok, true, JSON.stringify(r3));
  assert.equal(r3.value, 42);
});

test("post-await while(true){} infinite loop terminates on timeout and cancel without killing runner", async (t) => {
  let readStarted;
  const readStartedPromise = new Promise((r) => {
    readStarted = r;
  });
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.read") {
      if (msg.args.path === "spin-cancel.txt") readStarted?.();
      return { path: msg.args.path, content: "ok" };
    }
    return { ok: true };
  });
  t.after(() => runner.close());
  const ready = await runner.ready();

  // 1. Post-Promise.resolve() infinite loop hits timeout cleanly and preserves pre-loop logs
  const r1 = await runner.exec(
    "post-await-spin-1",
    `
      console.log("before-spin");
      await Promise.resolve();
      while (true) {}
    `,
    1000,
  );
  assert.equal(r1.ok, false);
  assert.equal(r1.error.code, "TIMEOUT");
  assert.deepEqual(r1.logs, ["before-spin"]);

  // Runner process is still alive (ping works) and replacement worker runs next call cleanly
  const pong = await runner.ping("after-spin-1");
  assert.equal(pong.type, "pong");
  assert.equal(runner.child.pid, ready.pid);

  // 2. Post-RPC await infinite loop hits timeout cleanly
  const r2 = await runner.exec(
    "post-await-spin-2",
    `
      await h.read("spin.txt");
      while (true) {}
    `,
    80,
  );
  assert.equal(r2.ok, false);
  assert.equal(r2.error.code, "TIMEOUT");

  // 3. Cancel terminates a post-await infinite loop promptly even with long timeout
  const cancelExec = runner.exec(
    "post-await-spin-cancel",
    `
      await h.read("spin-cancel.txt");
      while (true) {}
    `,
    5000,
  );
  await readStartedPromise;
  await new Promise((r) => setTimeout(r, 15));
  const tCancel = Date.now();
  runner.cancel("post-await-spin-cancel", "host aborted spin");
  const r3 = await cancelExec;
  assert.equal(r3.ok, false);
  assert.equal(r3.error.code, "CANCELLED");
  assert.ok(Date.now() - tCancel < 2000, "cancel should terminate spinning worker promptly");

  // 4. Subsequent normal exec succeeds
  const rAfter = await runner.exec("after-spins", "return 'healthy';", 2000);
  assert.equal(rAfter.ok, true, JSON.stringify(rAfter));
  assert.equal(rAfter.value, "healthy");
});

test("MAX_LOG_CHARS enforces budget before appending a single huge string", async (t) => {
  const runner = new RunnerHarness();
  t.after(() => runner.close());
  await runner.ready();

  const maxChars = 256 * 1024;
  const rSingle = await runner.exec(
    "huge-log-single",
    `
      console.log("a".repeat(2 * 1024 * 1024));
      return "ok";
    `,
    2000,
  );
  assert.equal(rSingle.ok, true, JSON.stringify(rSingle));
  assert.equal(rSingle.logs.length, 1);
  assert.equal(rSingle.logs[0].length, maxChars);
  assert.equal(rSingle.logs_truncated, true);
  assert.equal(rSingle.dropped_log_calls, 0);
  assert.equal(rSingle.dropped_error_calls, 0);

  const rPartial = await runner.exec(
    "huge-log-partial",
    `
      console.log("hello");
      console.warn("b".repeat(1024 * 1024));
      console.error("after-budget");
      return "ok";
    `,
    2000,
  );
  assert.equal(rPartial.ok, true, JSON.stringify(rPartial));
  assert.equal(rPartial.logs.length, 2);
  assert.equal(rPartial.logs[0], "hello");
  assert.ok(rPartial.logs[1].startsWith("[warn] "));
  assert.equal(rPartial.logs[0].length + rPartial.logs[1].length, maxChars);
  assert.equal(rPartial.logs_truncated, true);
  assert.equal(rPartial.dropped_log_calls, 1);
  assert.equal(rPartial.dropped_error_calls, 1);
});

test("draining blocks logging and return/state mutation while waiting on unawaited RPCs", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.read") {
      await new Promise((r) => setTimeout(r, 15));
      return { path: msg.args.path, content: "fast" };
    }
    if (msg.tool === "h.write") {
      await new Promise((r) => setTimeout(r, 60));
      return { path: msg.args.path, ok: true };
    }
    return { ok: true };
  });
  t.after(() => runner.close());
  await runner.ready();

  const res = await runner.exec(
    "draining-blocks-logs",
    `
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
    `,
    2000,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.deepEqual(res.value, { status: "clean" });
  assert.deepEqual(res.logs, ["before-return"]);
  assert.equal(res.drained_rpcs?.length, 2);
});

test("h.history and h.ledger forward through host JSON-RPC bridge", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.history") {
      return { ok: true, forwarded: "history", args: msg.args };
    }
    if (msg.tool === "h.ledger") {
      if (msg.args.action === "delete") {
        throw Object.assign(new Error("readonly session blocks ledger mutations"), {
          code: "PERMISSION_DENIED",
          detail: { action: "delete" },
        });
      }
      return { ok: true, forwarded: "ledger", args: msg.args };
    }
    throw new Error("unexpected tool: " + msg.tool);
  });
  t.after(() => runner.close());
  await runner.ready();

  const res = await runner.exec(
    "history-ledger-rpc",
    `
      const h1 = await h.history({ action: "search", query: "auth", limit: 5 });
      const h2 = await h.history("shorthand query");
      const h3 = await h.history({ action: "read", seq: 42 });
      const h4 = await h.history();
      const l1 = await h.ledger({ action: "get", kind: "fact" });
      const l2 = await h.ledger({ action: "upsert", kind: "plan", content: "step 1", is_pinned: true });
      const l3 = await h.ledger();
      let denied = null;
      try {
        await h.ledger({ action: "delete", note_id: "n1" });
      } catch (e) {
        denied = { isError: e instanceof Error, code: e.code, action: e.detail?.action };
      }
      return { h1, h2, h3, h4, l1, l2, l3, denied };
    `,
    2000,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.deepEqual(res.value.h1, {
    ok: true,
    forwarded: "history",
    args: { action: "search", query: "auth", limit: 5 },
  });
  assert.deepEqual(res.value.h2, {
    ok: true,
    forwarded: "history",
    args: { action: "search", query: "shorthand query" },
  });
  assert.deepEqual(res.value.h3, { ok: true, forwarded: "history", args: { action: "read", seq: 42 } });
  assert.deepEqual(res.value.h4, { ok: true, forwarded: "history", args: {} });
  assert.deepEqual(res.value.l1, { ok: true, forwarded: "ledger", args: { action: "get", kind: "fact" } });
  assert.deepEqual(res.value.l2, {
    ok: true,
    forwarded: "ledger",
    args: { action: "upsert", kind: "plan", content: "step 1", is_pinned: true },
  });
  assert.deepEqual(res.value.l3, { ok: true, forwarded: "ledger", args: {} });
  assert.deepEqual(res.value.denied, { isError: true, code: "PERMISSION_DENIED", action: "delete" });
  assert.deepEqual(
    runner.rpcCalls.map(({ tool, args }) => [tool, args]),
    [
      ["h.history", { action: "search", query: "auth", limit: 5 }],
      ["h.history", { action: "search", query: "shorthand query" }],
      ["h.history", { action: "read", seq: 42 }],
      ["h.history", {}],
      ["h.ledger", { action: "get", kind: "fact" }],
      ["h.ledger", { action: "upsert", kind: "plan", content: "step 1", is_pinned: true }],
      ["h.ledger", {}],
      ["h.ledger", { action: "delete", note_id: "n1" }],
    ],
  );
});

test("h.apply_patch accepts positional string and object overloads ({ patch, partial })", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.apply_patch") {
      return { ok: true, args: msg.args };
    }
    throw new Error("unexpected tool: " + msg.tool);
  });
  t.after(() => runner.close());
  await runner.ready();

  const res = await runner.exec(
    "apply-patch-overloads",
    `
      const p1 = await h.apply_patch("*** Begin Patch\\n*** End Patch");
      const p2 = await h.apply_patch("*** Begin Patch\\n*** End Patch", { partial: true });
      const p3 = await h.apply_patch({ patch: "*** Begin Patch\\n*** End Patch" });
      const p4 = await h.apply_patch({ patch: "*** Begin Patch\\n*** End Patch", partial: true });
      const p5 = await h.apply_patch({ patchText: "*** Begin Patch\\n*** End Patch", partial: false });
      return { p1, p2, p3, p4, p5 };
    `,
    2000,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.deepEqual(
    runner.rpcCalls.map(({ tool, args }) => [tool, args]),
    [
      ["h.apply_patch", { patch: "*** Begin Patch\n*** End Patch" }],
      ["h.apply_patch", { patch: "*** Begin Patch\n*** End Patch", partial: true }],
      ["h.apply_patch", { patch: "*** Begin Patch\n*** End Patch" }],
      ["h.apply_patch", { patch: "*** Begin Patch\n*** End Patch", partial: true }],
      ["h.apply_patch", { patch: "*** Begin Patch\n*** End Patch", partial: false }],
    ],
  );
});

test("lone surrogates leave the runner as U+FFFD instead of unparsable JSON", async (t) => {
  const runner = new RunnerHarness(async (msg) => msg.args);
  t.after(() => runner.close());
  await runner.ready();
  const rawLines = [];
  runner.rl.on("line", (line) => rawLines.push(line));

  const res = await runner.exec(
    "surrogates",
    String.raw`
      const half = "ok 😀".slice(0, 4);
      console.log(half);
      console.log("tail " + "😀".slice(1) + " 😀 " + "\\ud83d \\\\ud83d");
      const echoed = await h.write("a.txt", half);
      return { [half]: half, echoed };
    `,
  );
  assert.equal(res.ok, true, JSON.stringify(res));
  assert.deepEqual(res.logs, ["ok \uFFFD", "tail \uFFFD 😀 \\ud83d \\\\ud83d"]);
  assert.deepEqual(res.value, { "ok \uFFFD": "ok \uFFFD", echoed: { path: "a.txt", content: "ok \uFFFD" } });
  // serde_json rejects a \udXXX escape that is not half of a pair, and the whole line with it.
  for (const line of rawLines) assert.doesNotMatch(line, /(?<!\\)(?:\\\\)*\\ud[89a-f]/i);
});

test("a script left running by a timeout or cancel cannot stall the next call", async (t) => {
  let started;
  const runner = new RunnerHarness(async () => {
    started?.();
    return await new Promise(() => {});
  });
  t.after(() => runner.close());
  const ready = await runner.ready();
  const retryLoop = "for (;;) { try { await h.bash('x'); } catch {} }";

  const timedOut = await runner.exec("retry-timeout", retryLoop, 80);
  assert.equal(timedOut.error.code, "TIMEOUT");
  assert.equal("abandoned" in timedOut, false);
  const afterTimeout = await runner.exec("after-timeout", "return 1;", 1000);
  assert.equal(afterTimeout.ok, true, JSON.stringify(afterTimeout));

  const startedPromise = new Promise((resolve) => {
    started = resolve;
  });
  const cancelled = runner.exec("retry-cancel", retryLoop, 5000);
  await startedPromise;
  runner.cancel("retry-cancel");
  assert.equal((await cancelled).error.code, "CANCELLED");
  const afterCancel = await runner.exec("after-cancel", "return 2;", 1000);
  assert.equal(afterCancel.ok, true, JSON.stringify(afterCancel));
  assert.equal(runner.child.pid, ready.pid);
});

test("a failed or never issued h.* call is reported even when the script did not await it", async (t) => {
  const runner = new RunnerHarness(async (msg) => {
    if (msg.tool === "h.edit") {
      throw Object.assign(new Error("anchor not found"), { code: "ANCHOR_MISMATCH", detail: { path: msg.args.path } });
    }
    return { path: msg.args.path, content: "x" };
  });
  t.after(() => runner.close());
  await runner.ready();

  // The edit fails while the script is busy with something else.
  const failed = await runner.exec("lost-failure", `h.edit("a.txt", [], "r1"); await h.read("b.txt"); return "done";`);
  assert.equal(failed.ok, false, JSON.stringify(failed));
  assert.equal(failed.error.code, "ANCHOR_MISMATCH");
  assert.match(failed.error.message, /anchor not found[\s\S]*await/);
  assert.equal(failed.error.detail.path, "a.txt");

  // The edit is attempted only after the script has returned.
  const issued = runner.rpcCalls.length;
  const never = await runner.exec(
    "never-issued",
    `["a.txt"].forEach(async (f) => { for (let i = 0; i < 9; i++) await null; await h.edit(f, [], "r1"); }); return "done";`,
  );
  assert.equal(never.ok, false, JSON.stringify(never));
  assert.equal(never.error.code, "CALL_NOT_AWAITED");
  assert.match(never.error.message, /h\.edit/);
  assert.equal(runner.rpcCalls.length, issued);

  // The reads land, but the code waiting for them never resumes.
  const dropped = await runner.exec(
    "dropped-continuation",
    `["a.txt", "b.txt"].forEach(async (f) => { await h.read(f); await h.write(f, "y"); }); return "done";`,
  );
  assert.equal(dropped.ok, true, JSON.stringify(dropped));
  assert.equal(dropped.value, "done");
  assert.equal(dropped.warnings?.length, 1);
  assert.match(dropped.warnings[0], /2 h\.\* call.*h\.read x2.*await/);

  // Handling the failure later, or on purpose, stays a success without noise.
  const handled = await runner.exec(
    "handled-late",
    `
      const p = h.edit("a.txt", [], "r1");
      await h.read("b.txt");
      const code = await p.catch((e) => e.code);
      h.edit("a.txt", [], "r1").catch(() => {});
      await h.read("c.txt");
      return code;
    `,
  );
  assert.equal(handled.ok, true, JSON.stringify(handled));
  assert.equal(handled.value, "ANCHOR_MISMATCH");
  assert.equal("warnings" in handled, false);

  // Leftovers of one call never leak into the next one.
  const next = await runner.exec("next", "return 1;");
  assert.equal(next.ok, true, JSON.stringify(next));
});
