// Buffer, URL, path, crypto, the text codecs and structuredClone of the sandbox do what those of Node do.
import assert from "node:assert/strict";
import crypto from "node:crypto";
import path from "node:path";
import test from "node:test";
import { startRunner } from "../helpers.mjs";

const AsyncFunction = (async () => {}).constructor;

/** The result of a script, which must be the same in Node itself. */
async function sameAsNode(runner, script) {
  const native = await new AsyncFunction("path", "crypto", script)(path, crypto);
  const { value } = await runner.run(script);
  assert.deepEqual(value, native);
  return value;
}

test("paths, URLs, text, hashes and base64 come out as in Node", async (t) => {
  const runner = await startRunner(t);
  const value = await sameAsNode(
    runner,
    `
      const url = new URL("https://example.com/a?k=1");
      url.searchParams.set("k", "2");
      url.searchParams.append("m", "3");
      const decoder = new TextDecoder();
      const { read, written } = new TextEncoder().encodeInto("abc", new Uint8Array(4));
      return {
        paths: [path.join("src", "main.rs"), path.posix.join("src", "main.rs"), path.parse("src/main.rs").base],
        url: [url.href, url.searchParams.get("k"), [...url.searchParams.entries()]],
        streamed: decoder.decode(new Uint8Array([0xe4, 0xb8]), { stream: true }) + decoder.decode(new Uint8Array([0xad])),
        encoded: [read, written, new TextDecoder().decode(new TextEncoder().encode("hi"))],
        sha256: crypto.createHash("sha256").update("hello").digest("hex"),
        hmac: crypto.createHmac("sha256", "secret").update("msg").digest("hex"),
        random: [Buffer.isBuffer(crypto.randomBytes(16)), crypto.randomBytes(16).length, crypto.randomUUID().length],
        base64: [Buffer.from("aGVsbG8=", "base64").toString("utf8"), atob(btoa("hello")), btoa(undefined)],
        concat: Buffer.concat([Buffer.from("hel"), Buffer.from("lo")]).toString("utf8"),
      };
    `,
  );
  assert.equal(value.url[0], "https://example.com/a?k=2&m=3");
  assert.equal(value.streamed, "中");
});

test("atob and btoa without an argument throw", async (t) => {
  const runner = await startRunner(t);
  const { value } = await runner.run(`
    return [atob, btoa].map((f) => {
      try { return f(); } catch (e) { return [e.name, e.message]; }
    });
  `);
  assert.deepEqual(value, [
    ["TypeError", "Failed to execute 'atob': 1 argument required, but only 0 present."],
    ["TypeError", "Failed to execute 'btoa': 1 argument required, but only 0 present."],
  ]);
});

test("Buffer writes no part of a character, and takes the elements of a typed array", async (t) => {
  const runner = await startRunner(t);
  const value = await sameAsNode(
    runner,
    `
      const written = (size, ...args) => {
        const buffer = Buffer.alloc(size);
        return [buffer.write(...args), buffer.toString("hex")];
      };
      const hex = (source) => Buffer.from(source).toString("hex");
      return {
        written: [
          written(2, "中"),
          written(3, "中a", 0, "utf16le"),
          written(3, "a中", "utf16le"),
          written(5, "a中b", "utf8"),
        ],
        u16: hex(new Uint16Array([0x1234, 0x5678])),
        bytesOfU16: hex(new Uint16Array([0x1234, 0x5678]).buffer),
        i32: hex(new Int32Array([-1, 0x102])),
        f32: hex(new Float32Array([1.5, 2.5])),
      };
    `,
  );
  assert.deepEqual(value.written[0], [0, "0000"]);
  assert.equal(value.u16, "3478");
});

test("Buffer reads and writes every kind of number as Node does", async (t) => {
  const runner = await startRunner(t);
  const value = await sameAsNode(
    runner,
    `
      const kinds = [
        ["UInt8", 1, 200], ["Int8", 1, -100],
        ["UInt16", 2, 0xabcd], ["Int16", 2, -12345],
        ["UInt32", 4, 0xdeadbeef], ["Int32", 4, -123456789],
        ["Float", 4, -0.15625], ["Double", 8, Math.PI],
        ["BigUInt64", 8, 0xfedcba9876543210n], ["BigInt64", 8, -1234567890123456789n],
      ];
      const results = {};
      for (const [kind, size, number] of kinds) {
        for (const order of size === 1 ? [""] : ["BE", "LE"]) {
          for (const name of [kind + order, (kind + order).replace("UInt", "Uint")]) {
            const buffer = Buffer.alloc(10);
            const end = buffer["write" + name](number, 1);
            const read = [buffer["read" + name](1), buffer["read" + name]()].map(String);
            results[name] = [end, buffer.toString("hex"), ...read];
          }
        }
      }
      return results;
    `,
  );
  assert.equal(Object.keys(value).length, 25);
  assert.deepEqual(value.Uint16LE, [3, "00cdab00000000000000", "43981", "52480"]);
});

test("Buffer.indexOf finds what the one of Node finds", async (t) => {
  const runner = await startRunner(t);
  const value = await sameAsNode(
    runner,
    `
      const text = Buffer.from("abcabc");
      const starts = [undefined, 0, 1, 3, 6, 9, -1, -3, -9, 1.9, NaN, {}, null, "utf8"];
      const values = ["", "c", "bc", "x", 98, 354, Buffer.from("ca")];
      return values.map((value) => starts.map((start) => text.indexOf(value, start)));
    `,
  );
  assert.deepEqual(value[1].slice(0, 5), [2, 2, 2, 5, -1]);
});

test("the old form new Buffer(..) takes text, a size and bytes", async (t) => {
  const runner = await startRunner(t);
  const { value } = await runner.run(`
    const buffers = [
      new Buffer("h\u00e9"),
      new Buffer("aGk=", "base64"),
      new Buffer(3),
      new Buffer([1, 2]),
      new Buffer(new Uint8Array([4, 5]).buffer),
    ];
    return buffers.map((buffer) => [Buffer.isBuffer(buffer), buffer.toString("hex")]);
  `);
  assert.deepEqual(value, [
    [true, "68c3a9"],
    [true, "6869"],
    [true, "000000"],
    [true, "0102"],
    [true, "0405"],
  ]);
});

test("structuredClone keeps cycles and shared memory, and moves what is listed in transfer", async (t) => {
  const runner = await startRunner(t);
  const value = await sameAsNode(
    runner,
    `
      const cyclic = { m: new Map([["x", new Set([1, 2])]]), d: new Date(1000) };
      cyclic.self = cyclic;
      const cycle = structuredClone(cyclic);

      const memory = new ArrayBuffer(8);
      const views = { v1: new Uint8Array(memory, 0, 4), v2: new Uint16Array(memory, 4, 2), v3: Buffer.from(memory, 2, 4) };
      views.v2[0] = 0x1234;
      const { v1, v2, v3 } = structuredClone(views);
      v1[2] = 0xab;

      class Foo {
        constructor() { this.a = 1; this.b = "x"; }
        method() { return 42; }
      }
      const foo = structuredClone(Object.defineProperty(new Foo(), "hidden", { value: 99, enumerable: false }));

      const moved = new ArrayBuffer(4);
      new Uint8Array(moved).set([10, 20, 30, 40]);
      const { bytes, view } = structuredClone({ bytes: moved, view: new Uint8Array(moved, 1, 2) }, { transfer: [moved] });
      return {
        cycle: [cycle.self === cycle, cycle.m.get("x").has(2), cycle.d.getTime()],
        shared: [v1.buffer === v2.buffer, v1.buffer === v3.buffer, v1.buffer !== memory, v2.byteOffset, v2[0], v3[0]],
        instance: [Object.entries(foo), Object.getPrototypeOf(foo) === Object.prototype, "method" in foo, "hidden" in foo],
        source: [moved.detached, moved.byteLength],
        target: [bytes instanceof ArrayBuffer, [...new Uint8Array(bytes)], [...view], view.buffer === bytes],
      };
    `,
  );
  assert.deepEqual(value.shared, [true, true, true, 4, 0x1234, 0xab]);
  assert.deepEqual(value.instance, [
    [
      ["a", 1],
      ["b", "x"],
    ],
    true,
    false,
    false,
  ]);
  assert.deepEqual(value.source, [true, 0]);

  // Node makes a Uint8Array of a Buffer.
  const { value: special } = await runner.run(`
    const failure = (value, transfer) => {
      try { return structuredClone(value, { transfer }); } catch (e) { return e.name; }
    };
    const memory = new ArrayBuffer(4);
    const view = new Uint8Array(4);
    const buffer = structuredClone({ buffer: Buffer.from("ab") }).buffer;
    return [Buffer.isBuffer(buffer) && buffer.toString("utf8"), failure(view, [view]), failure(memory, [memory, memory])];
  `);
  assert.deepEqual(special, ["ab", "DataCloneError", "DataCloneError"]);
});

test("crypto.getRandomValues and crypto.subtle.digest work as in Node", async (t) => {
  const runner = await startRunner(t);
  await sameAsNode(
    runner,
    `
      const filled = (array) => crypto.getRandomValues(array) === array && array.some((x) => x !== 0);
      const digest = async (algorithm) => {
        const bytes = await crypto.subtle.digest(algorithm, new TextEncoder().encode("hello"));
        return [bytes instanceof ArrayBuffer, Buffer.from(bytes).toString("hex")];
      };
      return {
        filled: [filled(new Uint16Array(16)), filled(new Int32Array(8))],
        digests: [await digest("SHA-1"), await digest({ name: "sha-256" }), await digest("SHA-384"), await digest("SHA-512")],
      };
    `,
  );
  const { value } = await runner.run(`
    const failure = async (f) => {
      try { return await f(); } catch (e) { return { name: e.name, code: e.code, message: e.message }; }
    };
    const data = new Uint8Array(1);
    return [
      await failure(() => crypto.getRandomValues(new Uint8Array(65537))),
      await failure(() => crypto.getRandomValues(new Float32Array(4))),
      await failure(() => crypto.subtle.digest("MD5", data)),
      await failure(() => crypto.subtle.encrypt({}, {}, data)),
    ];
  `);
  const [tooLong, float, algorithm, method] = value;
  assert.deepEqual([tooLong.name, tooLong.code], ["QuotaExceededError", 22]);
  assert.equal(float.name, "TypeMismatchError");
  assert.equal(algorithm.name, "NotSupportedError");
  assert.equal(method.code, "CAPABILITY_UNSUPPORTED");
  assert.match(method.message, /not supported/i);
});
