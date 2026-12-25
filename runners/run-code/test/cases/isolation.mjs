// What a script cannot reach, and what does not outlive its call.
import assert from "node:assert/strict";
import test from "node:test";
import { startRunner, toolError } from "../helpers.mjs";

test("a call starts with fresh globals and prototypes, and Node is out of its reach", async (t) => {
  const runner = await startRunner(t);
  const first = await runner.run(`
    globalThis.leakedSecret = "secret-from-call-1";
    var leakedVar = 999;
    Object.prototype.pollutedFlag = "bad";
    console.log("hello", 42);
    return {
      hasProcess: typeof process !== "undefined",
      hasRequire: typeof require !== "undefined",
      secret: globalThis.leakedSecret,
    };
  `);
  assert.deepEqual(first.value, { hasProcess: false, hasRequire: false, secret: "secret-from-call-1" });
  assert.deepEqual(first.logs, ["hello 42"]);

  const second = await runner.run(`
    return [typeof globalThis.leakedSecret, typeof leakedSecret, typeof leakedVar, typeof ({}).pollutedFlag];
  `);
  assert.deepEqual(second.value, ["undefined", "undefined", "undefined", "undefined"]);

  const dynamicImport = await runner.exec("import", 'await import("node:fs");');
  assert.equal(dynamicImport.ok, false);
});

test("nothing a script gets hold of leads to the host", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) => {
    if (tool === "h.read") return { path: args.path, content: "ok" };
    throw toolError("PERMISSION_DENIED", "denied", { path: args.path });
  });
  const { value } = await runner.run(`
    const url = new URL("http://a/b?x=1");
    const buf = Buffer.from("hello");
    const denied = await h.write("b.txt", "x").catch((e) => e);
    const bytes = new ArrayBuffer(4);
    const functions = {
      "h.read": h.read,
      "h.write": h.write,
      "h.signal": h.signal.constructor,
      "h.signal.addEventListener": h.signal.addEventListener,
      "error of h.write": denied.constructor,
      "console.log": console.log,
      setTimeout,
      "Buffer.from": Buffer.from,
      "a buffer": buf.constructor,
      "path.join": path.join,
      "crypto.createHash": crypto.createHash,
      URL,
      "searchParams.get": url.searchParams.get,
      "TextEncoder.encode": new TextEncoder().encode,
      structuredClone,
      "a moved buffer": structuredClone(bytes, { transfer: [bytes] }).constructor,
      "a digest": (await crypto.subtle.digest("SHA-256", new Uint8Array(1))).constructor,
      atob,
    };
    // A function of the host would build this one in the host, where there is a process.
    const contained = Object.entries(functions).filter(([, f]) => {
      try {
        f.constructor("return process")();
        return false;
      } catch {
        return true;
      }
    });
    return {
      all: Object.keys(functions),
      contained: contained.map(([name]) => name),
      hasBridge: "__harnessBridge" in globalThis,
      hasProcess: typeof process !== "undefined",
      timerHandle: typeof setTimeout(() => {}, 1000),
      fromTheSandbox: {
        result: (await h.read("a.txt")) instanceof Object,
        error: denied instanceof Error,
        parsedPath: path.parse("src/main.rs") instanceof Object,
        clone: structuredClone({ a: [1] }) instanceof Object,
        buffer: buf instanceof Uint8Array,
      },
      denied: { code: denied.code, path: denied.detail.path },
    };
  `);
  assert.equal(value.all.length, 18);
  assert.deepEqual(value.contained, value.all);
  assert.deepEqual([value.hasBridge, value.hasProcess, value.timerHandle], [false, false, "number"]);
  assert.deepEqual(value.fromTheSandbox, { result: true, error: true, parsedPath: true, clone: true, buffer: true });
  assert.deepEqual(value.denied, { code: "PERMISSION_DENIED", path: "b.txt" });
});

test("changes to built-in objects end with the call", async (t) => {
  const runner = await startRunner(t);
  const objects = `const objects = {
    Array: Array.prototype, Uint8Array: Uint8Array.prototype, Error: Error.prototype, AbortSignal: AbortSignal.prototype,
    "Buffer.prototype": Buffer.prototype, Buffer, URL: URL.prototype, URLSearchParams: URLSearchParams.prototype,
    TextEncoder: TextEncoder.prototype, TextDecoder: TextDecoder.prototype, path, "path.posix": path.posix, crypto,
  };`;
  const marked = await runner.run(`${objects}
    for (const object of Object.values(objects)) object.marker = 1;
    return [Object.values(objects).filter((x) => x.marker === 1).length, Buffer.from("hi").marker, new URL("http://a").marker];
  `);
  assert.deepEqual(marked.value, [13, 1, 1]);
  const next = await runner.run(`${objects}
    return Object.keys(objects).filter((name) => objects[name].marker !== undefined);
  `);
  assert.deepEqual(next.value, []);
});
