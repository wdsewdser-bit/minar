// What a script cannot reach, and what does not outlive its call.
import assert from "node:assert/strict";
import test from "node:test";
import { startRunner, toolError } from "../helpers.mjs";

test("nothing a script gets hold of leads to Node", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) => {
    if (tool === "h.read") return { path: args.path, outline: [{ line: 1 }] };
    throw toolError("PERMISSION_DENIED", "denied", { path: args.path });
  });
  const { value } = await runner.run(`
    const thrownBy = async (action) => {
      try {
        await action();
        throw "nothing was thrown";
      } catch (e) {
        return e;
      }
    };
    const url = new URL("http://a/b?x=1");
    const read = await h.read("a.txt");
    const denied = await thrownBy(() => h.write("b.txt", "x"));
    const clone = structuredClone({ list: [1] });
    const bytes = new ArrayBuffer(4);
    let places;
    const { prepareStackTrace } = Error;
    Error.prepareStackTrace = (_error, frames) => { places = frames; };
    new Error("x").stack;
    Error.prepareStackTrace = prepareStackTrace;

    const ofTheSandbox = {
      "constructor of the global": globalThis.constructor,
      h, "h.read": h.read, "h.signal": h.signal, "h.signal.addEventListener": h.signal.addEventListener,
      "result of h.read": read, "list in it": read.outline, "object in that": read.outline[0],
      "error of h.write": denied, "its detail": denied.detail,
      console, "console.log": console.log, setTimeout, structuredClone, clone, "list of the clone": clone.list,
      "moved buffer": structuredClone(bytes, { transfer: [bytes] }),
      path, "path.join": path.join, "path.parse()": path.parse("src/main.rs"), "error of path": await thrownBy(() => path.join(5)),
      Buffer, "Buffer.from": Buffer.from, buffer: Buffer.from("hello"), "error of a buffer": await thrownBy(() => Buffer.alloc(-1)),
      URL, url, searchParams: url.searchParams, "error of URL": await thrownBy(() => new URL("b")),
      TextEncoder, "encoded text": new TextEncoder().encode("x"), atob, "error of atob": await thrownBy(() => atob("%")),
      crypto, hash: crypto.createHash("sha256"), "error of crypto": await thrownBy(() => crypto.createHash("none")),
      digest: await crypto.subtle.digest("SHA-256", new Uint8Array(1)),
      "promise of import()": Promise.resolve(import("node:fs")).catch(() => {}),
      places, "a place": places[0], "a receiver": places.map((place) => place.getThis()).find((x) => x) ?? {},
    };
    // These two come from Node itself.
    const strange = new Error("x");
    Object.defineProperty(strange, "message", { value: { toString: () => ({}) } });
    const foreign = {
      globalThis,
      "error of import()": await thrownBy(() => import("node:fs")),
      "error of an error": await thrownBy(() => strange.stack),
    };
    // A host operation that fails on what the changed method gives it.
    const { join } = Array.prototype;
    Array.prototype.join = () => 5;
    ofTheSandbox["error of the host"] = await thrownBy(() => console.log("x"));
    Array.prototype.join = join;

    // What is not of the sandbox could compile code outside of it, where there is a process.
    const leadsOut = (object) => {
      try {
        return object.constructor.constructor("return typeof process")() !== "undefined";
      } catch {
        return false;
      }
    };
    return {
      strangers: Object.keys(ofTheSandbox).filter((name) => !(ofTheSandbox[name] instanceof Object)),
      waysOut: Object.entries({ ...ofTheSandbox, ...foreign }).filter(([, object]) => leadsOut(object)).map(([name]) => name),
      globals: [typeof process, typeof require, typeof __harnessBridge, typeof setTimeout(() => {}, 1000)],
      evaluated: [eval("1 + 1"), new Function("return typeof process")()],
      "WebAssembly gives": (await thrownBy(() => new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])))).name,
    };
  `);
  assert.deepEqual(value, {
    strangers: [],
    waysOut: [],
    globals: ["undefined", "undefined", "undefined", "number"],
    evaluated: [2, "undefined"],
    "WebAssembly gives": "CompileError",
  });
});

test("what a script changes in its globals ends with the call", async (t) => {
  const runner = await startRunner(t);
  const objects = `const objects = {
    globalThis, Object: Object.prototype, Array: Array.prototype, Uint8Array: Uint8Array.prototype, Error: Error.prototype,
    AbortSignal: AbortSignal.prototype, Buffer, "Buffer.prototype": Buffer.prototype, URL: URL.prototype,
    URLSearchParams: URLSearchParams.prototype, TextEncoder: TextEncoder.prototype, TextDecoder: TextDecoder.prototype,
    path, "path.posix": path.posix, crypto,
  };`;
  const marked = await runner.run(`${objects}
    for (const object of Object.values(objects)) Object.defineProperty(object, "marker", { value: 1 });
    return [Object.values(objects).filter((x) => x.marker === 1).length, marker, Buffer.from("hi").marker, new URL("http://a").marker];
  `);
  assert.deepEqual(marked.value, [15, 1, 1, 1]);
  const next = await runner.run(`${objects}
    return Object.keys(objects).filter((name) => objects[name].marker !== undefined);
  `);
  assert.deepEqual(next.value, []);
});
