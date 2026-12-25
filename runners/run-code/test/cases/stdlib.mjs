// The parts of node that scripts find in the sandbox: each does what the one of node does with the same arguments.
import assert from "node:assert/strict";
import crypto from "node:crypto";
import path from "node:path";
import test from "node:test";
import { startRunner } from "../helpers.mjs";
import { each, failure, sameAsNode } from "../same_as_node.mjs";

// The old forms new Buffer(..) and Buffer(..) are among the cases.
process.noDeprecation = true;

// biome-ignore format: a table, one case per line
test("Buffer is made of texts, lists, views and memory as in node", (t) =>
  sameAsNode(t, [
    () =>
      each(
        ["utf8", "UTF-8", "hex", "base64", "base64url", "latin1", "binary", "ascii", "ucs2", "utf-16le", "nope", "", null, 5],
        (encoding) => [
          Buffer.isEncoding(encoding),
          ...each(["00ff\u00e9", "aGk=", "\u4e2d\ud800", ""], (text) => Buffer.from(text, encoding)),
          ...each(["00ff\u00e9", "aGk=", ""], (text) => Buffer.byteLength(text, encoding)),
        ],
      ),
    () =>
      each(
        [
          [1, 300, -1, 1.9, "7", null],
          [1n],
          new Uint16Array([0x1234, 1]),
          new Uint8Array([1, 2]).subarray(1),
          new DataView(new ArrayBuffer(2)),
          { length: 2, 0: 5 },
          { length: "2", 0: 5 },
          { length: -1 },
          { type: "Buffer", data: [1, 2] },
          { type: "Buffer", data: "ab" },
          { type: "Other", data: [1, 2] },
          new String("text"),
          { valueOf: () => [1, 2] },
          { valueOf: () => null, length: 1 },
          { [Symbol.toPrimitive]: (hint) => hint },
          { [Symbol.toPrimitive]: () => 5 },
          Object.create(null),
          new Set([1]),
          {},
          null,
          undefined,
          5,
          () => 1,
        ],
        (value) => Buffer.from(value),
      ),
    () =>
      each(
        [[], [1], [1, 2], [undefined, 2], [3], [4], [1, 3], [-1], ["1", "1"], [NaN, NaN], [0, -1], [1.5, 1.5]],
        (args) => Buffer.from(new Uint8Array([1, 2, 3]).buffer, ...args),
      ),
    () => {
      const bytes = new Uint8Array(4);
      Buffer.from(bytes.buffer)[0] = 7;
      Buffer.from(bytes)[1] = 8;
      Buffer.from(bytes.buffer).subarray(2)[0] = 9;
      return bytes;
    },
    () => Buffer.from(new SharedArrayBuffer(2)),
    () =>
      each(
        [
          [3],
          [3, 1],
          [3, "ab"],
          [3, "6162", "hex"],
          [3, "zz", "hex"],
          [3, "a", "nope"],
          [0, "a", "nope"],
          [3, new Uint8Array(0)],
          [2, ""],
          [1.5],
          [-1],
          [NaN],
          [Infinity],
          ["3"],
          [],
        ],
        (args) => Buffer.alloc(...args),
      ),
    () => each([2, 0, -1, "2"], (size) => [Buffer.allocUnsafe(size).length, Buffer.allocUnsafeSlow(size).length]),
    () =>
      each([["h\u00e9"], ["aGk=", "base64"], [3], [[1, 2]], [new Uint8Array([4, 5]).buffer, 1], [3, "hex"], []], (args) => [
        new Buffer(...args),
        Buffer(...args),
      ]),
    () => [Buffer.of(1, 300), Buffer.from("abc").map((byte) => byte + 1), Buffer.name, Buffer.from("a").constructor === Buffer],
    () => {
      const [ab, cd] = [Buffer.from("ab"), new Uint8Array([1, 2])];
      return each(
        [[[]], [[], -1], [[ab, cd]], [[ab, cd], 3], [[ab, cd], 2], [[ab, cd], 6], [[ab], -1], [[ab], 1.5], [[ab], "2"], ["ab"], [""], [["ab"]], [[ab, null]]],
        (args) => Buffer.concat(...args),
      );
    },
    () =>
      each([new Uint16Array(3), new ArrayBuffer(5), new SharedArrayBuffer(4), 5, [1], undefined], (value) => [
        Buffer.isBuffer(value),
        Buffer.byteLength(value),
      ]),
  ]));

// biome-ignore format: a table, one case per line
test("Buffer reads, writes, fills and copies the same range of bytes as in node", (t) =>
  sameAsNode(t, [
    () => each(["utf8", "hex", "base64", "base64url", "latin1", "ascii", "ucs2", "nope", null], (encoding) => Buffer.from([0x68, 0xc3, 0xa9, 0xff, 0x41, 0]).toString(encoding)),
    () =>
      each(
        [[], [1], [1, 3], [-1, 3], [1, -1], [9], [2, 1], [undefined, 2], [0, null], ["1", "3"], [0.9, 2.9], [NaN, NaN], [0, 99]],
        (range) => [
          Buffer.from("abcdef").toString("latin1", ...range),
          Buffer.from("abcdef").toLocaleString("hex", ...range),
          Buffer.from("abcdef").slice(...range),
        ],
      ),
    () => [String(Buffer.from("ab")), JSON.stringify(Buffer.from("ab")), Buffer.from("").toJSON()],
    () =>
      each(
        [
          ["abcdef"],
          ["\u4e2d\u4e2d"],
          ["a\u4e2d", "utf16le"],
          ["abc", 1],
          ["abcdef", 1, 2],
          ["616263", 2, "hex"],
          ["616263", 1, 1, "hex"],
          ["616263", 0, 2, ""],
          ["616", "hex"],
          ["zz", "hex"],
          ["ab", undefined, 1, "hex"],
          ["ab", 4],
          ["ab", 5],
          ["ab", -1],
          ["ab", 1.5],
          ["ab", "hex", 1],
          ["ab", 1, 9],
          ["ab", 1, 4],
          ["ab", 1, -1],
          ["ab", "nope"],
          [5],
          [],
        ],
        (args) => {
          const buffer = Buffer.alloc(4, 46);
          return [buffer.write(...args), buffer];
        },
      ),
    () =>
      each(
        [
          [0x141],
          [-1],
          [null],
          [1n],
          ["ab"],
          ["ab", 1],
          ["ab", 1, 4],
          ["\u4e2d", 1],
          ["6162", "hex"],
          ["6162", 1, "hex"],
          ["6162", 1, 4, "hex"],
          ["zz", "hex"],
          ["", 1],
          ["", 0, 5, "nope"],
          ["ab", undefined, 2, "hex"],
          ["ab", 0, 5, null],
          [Buffer.from("xy")],
          [new Uint16Array([0x6162]), 1],
          [new Uint8Array(0)],
          [new Uint8Array(0), 5],
          [1, 1, 3],
          [1, 3, 1],
          [1, 0.5, 2.5],
          ["xy", 1.5, 4.5],
          [1, undefined, 2],
          [1, -1],
          [1, 0, 6],
          [1, 9],
          [1, "2"],
          [1, 0, "2"],
        ],
        (args) => Buffer.alloc(5, 46).fill(...args),
      ),
    () =>
      each(
        [[], [1], [0, 2], [0, 2, 4], [3, 1, 9], [4], [9], [0, 6], [0, 7], [-1], [0, -1], [0, 0, -1], ["1", "2"], [0.9, 1.9, 3.9], [NaN, NaN], [0, 3, 2]],
        (args) => {
          const target = Buffer.alloc(4, 46);
          return [Buffer.from("abcdef").copy(target, ...args), target];
        },
      ),
    () => {
      const words = new Uint16Array(2);
      const own = Buffer.from("abcdef");
      return [Buffer.from([1, 2, 3]).copy(words, 1), words, own.copy(own, 2, 0, 4), own, each(["x", [1], undefined], (to) => own.copy(to))];
    },
    () =>
      each([2, 4, 8, 6, 3, 0], (size) => {
        const bytes = () => Buffer.from([1, 2, 3, 4, 5, 6, 7, 8].slice(0, size));
        return each(["swap16", "swap32", "swap64"], (swap) => bytes()[swap]());
      }),
  ]));

// biome-ignore format: a table, one case per line
test("Buffer compares and finds as in node", (t) =>
  sameAsNode(t, [
    () => {
      const texts = ["", "a", "ab", "b"].map((text) => Buffer.from(text));
      return texts.map((a) => texts.map((b) => [Buffer.compare(a, b), a.compare(b), a.equals(b)]));
    },
    () =>
      each(
        [[0], [1], [1, 3], [0, 3, 2], [0, 3, 2, 5], [3], [0, 0, 6], [9], [-1], [0, 4], [0, 3, 0, 9], [0, 3, -1], [1.5], ["1"], [null]],
        (range) => Buffer.from("abcdef").compare(Buffer.from("cde"), ...range),
      ),
    () => each(["a", [97], undefined], (other) => [Buffer.compare(Buffer.from("a"), other)]),
    () => each(["a", [97], undefined], (other) => [Buffer.compare(other, Buffer.from("a"))]),
    () => each(["a", undefined], (other) => Buffer.from("a").equals(other)),
    () => each(["a", undefined], (other) => Buffer.from("a").compare(other)),
    () => {
      const text = Buffer.from("abcabc");
      const starts = [undefined, 0, 1, 2, 3, 4, 6, 9, -1, -3, -9, 1.9, NaN, {}, null, "utf8", "hex", "nope"];
      return each(["", "c", "bc", "x", "6263", "abcabcabc", 98, 354, Buffer.from("ca"), new Uint8Array(0), {}, undefined], (value) =>
        each(starts, (start) => [text.indexOf(value, start), text.lastIndexOf(value, start), text.includes(value, start)]),
      );
    },
    () => {
      const text = Buffer.from("xabab", "utf16le");
      return each([undefined, 0, 1, 2, 5, -1, -4, -99], (start) => [
        text.indexOf("ab", start, "utf16le"),
        text.lastIndexOf("ab", start, "ucs2"),
        text.indexOf("\u6100", start, "utf16le"),
        text.lastIndexOf("\u7800", start, "UCS-2"),
        text.lastIndexOf("x", start, "utf-16le"),
      ]);
    },
    () => Buffer.from([1, 2, 3]).lastIndexOf("abc"),
  ]));

// Not in the table above: some versions of node 24 begin before an odd start and find what stands there.
test("a search for text of 16-bit units begins at the next even place", async (t) => {
  const runner = await startRunner(t);
  const { value } = await runner.run('return Buffer.from("xabab", "utf16le").indexOf("ab", 3, "utf16le");');
  assert.equal(value, 6);
});

// biome-ignore format: a table, one case per line
test("Buffer reads and writes numbers as in node", (t) =>
  sameAsNode(t, [
    () => {
      const kinds = { UInt8: 8, Int8: 8, UInt16: 16, Int16: 16, UInt32: 32, Int32: 32, Float: 24, Double: 53, BigUInt64: 64, BigInt64: 64 };
      return Object.entries(kinds).map(([kind, bits]) => {
        const big = kind.startsWith("Big");
        const limits = [-(2n ** BigInt(bits - 1)), 2n ** BigInt(bits - 1), 2n ** BigInt(bits)].flatMap((n) => [n - 1n, n]);
        const values = [...(big ? limits : limits.map(Number)), 0, 1.7, -1.7, "5", "x", NaN, undefined, 5n];
        const places = [undefined, 0, 1, 2, 5, 7, 8, 9, 10, -1, 0.5, NaN, "1", null];
        const names = (kind.endsWith("8") ? [""] : ["BE", "LE"]).flatMap((order) => [kind + order, (kind + order).replace("UInt", "Uint")]);
        return names.map((name) => [
          name,
          each(values, (value) => {
            const buffer = Buffer.alloc(9);
            return [buffer["write" + name](value, 1), buffer, buffer["read" + name](1)];
          }),
          each(places, (place) => [Buffer.from("abcdefghi")["read" + name](place), Buffer.alloc(9)["write" + name](big ? 1n : 1, place)]),
        ]);
      });
    },
    () =>
      ["UIntBE", "UIntLE", "IntBE", "IntLE", "UintBE", "UintLE"].map((name) =>
        each([1, 2, 3, 4, 5, 6, 0, 7, 1.5, "2", undefined], (size) => [
          Buffer.from([0x81, 2, 0x83, 4, 0x85, 6, 0x87])["read" + name](1, size),
          each([-(2 ** (8 * size - 1)) - 1, -(2 ** (8 * size - 1)), -1, 1.9, 2 ** (8 * size - 1), 2 ** (8 * size) - 1, 2 ** (8 * size)], (value) => {
            const buffer = Buffer.alloc(8);
            return [buffer["write" + name](value, 1, size), buffer];
          }),
        ]),
      ),
    () => each([undefined, 5, 6, -1, "1"], (place) => [Buffer.alloc(8).readUIntBE(place, 3), Buffer.alloc(8).writeIntLE(1, place, 3)]),
    () => each([undefined, 5, 6, -1, "1"], (place) => Buffer.alloc(8).writeIntLE(1, place, 3)),
  ]));

// biome-ignore format: a table, one case per line
test("texts are encoded and decoded as in node", (t) =>
  sameAsNode(t, [
    () => each([["h\u00e9\u4e2d\ud800"], [], [undefined], [5], [Symbol("x")]], (args) => new TextEncoder().encode(...args)),
    () =>
      each([["abc", 4], ["abc", 2], ["a\u4e2d", 3], ["", 1], [5, 2]], ([text, size]) => {
        const bytes = new Uint8Array(size);
        return [new TextEncoder().encodeInto(text, bytes), bytes];
      }),
    () => each([[1], undefined, new Uint16Array(2)], (target) => new TextEncoder().encodeInto("a", target)),
    () =>
      each([[], ["UTF8"], ["latin1"], ["utf-16le"], ["nope"], ["utf-8", { fatal: true }], ["utf-8", { ignoreBOM: true }], ["utf-8", null], ["utf-8", 5], [Symbol("x")]], (args) => {
        const decoder = new TextDecoder(...args);
        const texts = each([[0xef, 0xbb, 0xbf, 0x68, 0xe9], [0x68, 0]], (bytes) => decoder.decode(new Uint8Array(bytes)));
        return [decoder.encoding, decoder.fatal, decoder.ignoreBOM, texts];
      }),
    () => {
      const decoder = new TextDecoder();
      return [
        decoder.decode(new Uint8Array([0xe4, 0xb8]), { stream: true }),
        decoder.decode(new Uint8Array([0xad]), { stream: true }),
        decoder.decode(new Uint8Array([0xe4])),
        decoder.decode(new Uint8Array([0xe4]), { stream: true }),
        decoder.decode(),
        each([new Uint8Array([97]).buffer, new DataView(new Uint8Array([97]).buffer), "a", null, 5], (input) => decoder.decode(input)),
        each([null, undefined, 5], (options) => decoder.decode(new Uint8Array([97]), options)),
      ];
    },
    () => [failure(() => new TextDecoder("nope")), new TextEncoder().encoding],
    () => each(["hello", "aGk", " aGk= ", "", undefined, null, 5, {}, "\u4e2d", "a"], (text) => [atob(btoa(text))]),
    () => each(["aGk=", " aG k", "a", "a===", "\u4e2d", 1234, Symbol("x")], (text) => atob(text)),
    () => [failure(() => atob("a")), failure(() => btoa("\u4e2d")), failure(() => atob()), failure(() => btoa())],
  ]));

// biome-ignore format: a table, one case per line
test("paths are taken apart and put together as in node", (t) =>
  sameAsNode(t, [
    () =>
      [path, path.posix, path.win32].map((p) => [
        [p.sep, p.delimiter, Object.keys(p).sort(), p.join.name],
        each([["src", "..", "main.rs"], ["/a", "b"], ["C:\\a", "b"], [""], [], ["a", undefined], [5]], (args) => [p.join(...args), p.resolve("/r", ...args)]),
        each(["/a/b.tar.gz", "C:\\a\\b.txt", "a/", ".env", "", undefined, null, {}], (text) => [p.basename(text), p.dirname(text), p.extname(text), p.isAbsolute(text), p.normalize(text), p.parse(text)]),
        each([undefined, null, 5, "/a/b"], (text) => p.toNamespacedPath(text)),
        each([["b.txt", ".txt"], ["b.txt", undefined], ["b.txt", 5]], (args) => p.basename(...args)),
        each([{ dir: "/a", base: "b.c" }, { root: "/", name: "b", ext: "c" }, {}, null, "a"], (parts) => p.format(parts)),
        each([["/a/b", "/a/c/d"], ["C:\\a", "C:\\b"], ["/a"], []], (args) => p.relative(...args)),
        each([["a/b.js", "a/*.js"], ["a/b.js", "*.ts"], ["a"]], (args) => p.matchesGlob(...args)),
      ]),
    () => [failure(() => path.join("a", 5)), path.posix.win32 === path.win32, path.win32.posix === path.posix, path === path[path.sep === "/" ? "posix" : "win32"]],
  ]));

// Not in the table below: older versions of node 24 take null for no argument.
test("null is a text for URLSearchParams, as in the standard", async (t) => {
  const runner = await startRunner(t);
  const { value } = await runner.run("return String(new URLSearchParams(null));");
  assert.equal(value, "null=");
});

// biome-ignore format: a table, one case per line
test("URLs are parsed, changed and written as in node", (t) =>
  sameAsNode(t, [
    () => {
      const parts = ["href", "origin", "protocol", "username", "password", "host", "hostname", "port", "pathname", "search", "hash"];
      const all = (url) => parts.map((part) => url[part]);
      const values = ["", "x", "http:", "a.org:81", "81", "/p q", "?k=\u00e9", "#h", "https://b.org/", undefined, null, 5, Symbol("x")];
      return [
        all(new URL("https://us%20er:p@example.com:8080/a/b?x=1&y=2#h")),
        parts.map((part) =>
          each(values, (value) => {
            const url = new URL("https://user:p@example.com:8080/a?x=1#h");
            return [Reflect.set(url, part, value), all(url)];
          }),
        ),
      ];
    },
    () =>
      each([["https://a.org"], ["b", "https://a.org/x/"], ["b", undefined], ["b"], ["b", "nope"], ["https://a.org", null], [undefined], [], [Symbol("x")], [new URL("https://a.org")]], (args) => [
        ...each([(...a) => new URL(...a), URL.parse, URL.canParse], (make) => String(make(...args))),
      ]),
    () => {
      const url = new URL("https://a.org/?a=1&b=2");
      url.searchParams.set("a", "\u00e9 +");
      const before = url.href;
      url.search = "c=3";
      return [before, [...url.searchParams], Object.is(url.searchParams, url.searchParams), JSON.stringify({ url }), `${url}`, Object.keys(url)];
    },
    () => [failure(() => new URL("nope")), failure(() => new URL()), failure(() => new URLSearchParams().get()), failure(() => new URLSearchParams().append("a"))],
    () => {
      try {
        return new URL();
      } catch (error) {
        return Object.keys(error);
      }
    },
    () =>
      each(
        [
          undefined,
          "",
          "?a=1&b=%20+&a=2",
          5,
          { a: 1, b: null },
          { a: 1, [Symbol.iterator]: 5 },
          [["a", 1], new Set(["b", null])],
          new Map([["a", 1]]),
          new URLSearchParams("a=1&a=2"),
          Object.assign(() => 1, { a: 1 }),
          [["a"]],
          [["a", 1, 2]],
          ["ab"],
          [null],
          [{ 0: "a", 1: "b", length: 2 }],
          Symbol("x"),
        ],
        (init) => String(new URLSearchParams(init)),
      ),
    () => {
      const params = () => new URLSearchParams("a=1&b=2&a=3");
      const calls = [[], ["a"], ["a", undefined], ["a", "3"], ["a", 3, "more"], ["none"], [undefined, "1"], [Symbol("x")]];
      return ["append", "delete", "set", "get", "getAll", "has", "sort", "toString", "keys", "values", "entries"].map((method) =>
        each(calls, (args) => {
          const list = params();
          const result = list[method](...args);
          return [method, typeof result?.next === "function" ? [...result] : result, String(list), list.size];
        }),
      );
    },
    () => {
      const list = new URLSearchParams("a=1&b=2&c=3");
      const seen = [];
      const that = {};
      list.forEach(function (value, name, from) {
        seen.push(value, name, from === list, this === that);
        if (name === "a") from.delete("b");
      }, that);
      for (const [name] of list) if (seen.length < 20) list.append(name, seen.push(name));
      return [seen, String(list), each([undefined, "x"], (callback) => list.forEach(callback))];
    },
    () => [URL, URLSearchParams, AbortSignal, AbortController, TextEncoder, TextDecoder].map((Class) => [Class.name, Object.prototype.toString.call(Class.prototype)]),
  ]));

// biome-ignore format: a table, one case per line
test("hashes and random values are made as in node", (t) =>
  sameAsNode(t, [
    () => {
      const contents = [["h\u00e9"], ["6869", "hex"], ["686", "hex"], ["aGk", "base64"], ["hi", "nope"], ["hi", null], [Buffer.from("hi")], [new Uint16Array([1])], [new DataView(new ArrayBuffer(2))], [new ArrayBuffer(2)], [5], []];
      const encodings = ["hex", "base64", "base64url", "latin1", "nope", undefined, null, ""];
      const make = [() => crypto.createHash("sha256"), () => crypto.createHmac("sha1", "key"), () => crypto.createHmac("sha1", new Uint8Array([1, 2]).buffer), () => crypto.createHmac("sha1", Buffer.from("key"))];
      return make.map((hash) => [
        each(contents, (args) => hash().update("a").update(...args).digest("hex")),
        each(encodings, (encoding) => hash().update("a").digest(encoding)),
      ]);
    },
    () => {
      const first = crypto.createHash("sha1").update("a");
      const second = first.copy().update("b");
      return [first.digest("hex"), second.digest("hex"), failure(() => first.digest()), failure(() => first.update("c")), each([1], () => crypto.createHmac("sha1", "k").copy())];
    },
    () => {
      const hmac = crypto.createHmac("sha1", "k");
      return [hmac.digest("hex"), hmac.digest("hex"), hmac.digest()];
    },
    () => crypto.createHash("shake128", { outputLength: 4 }).copy({ outputLength: 3 }).digest(),
    () => crypto.createHmac("sha1", "6b", { encoding: "hex" }).digest("hex"),
    () => [failure(() => crypto.createHash("nope")), failure(() => crypto.createHash()), failure(() => crypto.randomInt(5, 1)), each([{}, null, 5], (name) => crypto.createHash(name))],
    () => each([["sha1", null], ["sha1"], [null, "k"], ["nope", "k"]], (args) => crypto.createHmac(...args)),
    () => each([0, 5, -1, "4", undefined, {}], (size) => [Buffer.isBuffer(crypto.randomBytes(size)), crypto.randomBytes(size).length]),
    () => each([[1], [3, 4], [0], [1.5], ["3"], [], [2, 1], [5, null]], (args) => crypto.randomInt(...args)),
    () => [crypto.randomUUID().length, new Set([crypto.randomUUID(), crypto.randomUUID()]).size, crypto.randomBytes(16).equals(crypto.randomBytes(16)), crypto.getHashes().includes("sha256")],
    () => {
      const [a, b] = [Buffer.from("ab"), new Uint8Array([97, 98])];
      return [crypto.timingSafeEqual(a, b), crypto.timingSafeEqual(a, Buffer.from("ac")), failure(() => crypto.timingSafeEqual(a, Buffer.from("a"))), each(["ab", null], (other) => crypto.timingSafeEqual(a, other))];
    },
    () =>
      each([new Uint8Array(65537), new Float32Array(4), new DataView(new ArrayBuffer(2))], (array) => crypto.getRandomValues(array)),
    () =>
      each([new Uint16Array(65536 / 2), new Uint8Array(new ArrayBuffer(48), 16, 16), new BigInt64Array(8), new Int8Array(0)], (array) => [
        crypto.getRandomValues(array) === array,
        array.length > 0 && array.some((item) => item !== 0 && item !== 0n),
        new Uint8Array(array.buffer, 0, array.byteOffset).some((item) => item !== 0),
      ]),
    async () => {
      const results = [];
      for (const algorithm of ["SHA-1", "sha-256", { name: "SHA-384" }, "SHA-512", "MD5", {}, null, undefined, 5]) {
        results.push(await crypto.subtle.digest(algorithm, new Uint8Array([1])).catch((error) => error.name === "TypeError" || [error.name, error.code]));
      }
      for (const data of [new Uint8Array([1, 2]).buffer, "text", undefined]) {
        results.push(await crypto.subtle.digest("SHA-1", data).catch((error) => error.name));
      }
      return results;
    },
  ]));

// Not compared with node, which changed the name of this error: TypeMismatchError in 24.17, TypeError in 24.24.
test("random values go only into a view", async (t) => {
  const runner = await startRunner(t);
  const run = () =>
    [5, "x", undefined].map((array) => {
      try {
        return crypto.getRandomValues(array);
      } catch (error) {
        return error.name;
      }
    });
  const { value } = await runner.run(`return (${run})();`);
  assert.deepEqual(value, ["TypeError", "TypeError", "TypeError"]);
});

// biome-ignore format: a table, one case per line
test("structuredClone copies what it can, and refuses the rest as in node", (t) =>
  sameAsNode(t, [
    () => {
      const shared = { deep: [1, undefined, null, "x", 1n, -0, NaN] };
      const value = { shared, again: shared, map: new Map([[shared, new Set([shared])]]), date: new Date(5), pattern: /a\/b/gi };
      value.self = value;
      const copy = structuredClone(value);
      return [copy, copy !== value, copy.self === copy, copy.shared === copy.again, copy.map.get(copy.shared).has(copy.shared), copy.shared !== shared];
    },
    () => {
      const list = [1];
      list[2] = 3;
      list.name = "n";
      const own = JSON.parse('{"__proto__": 1, "toString": 2}');
      class Foo {
        kept = 1;
        #hidden = 2;
        method() {
          return this.#hidden;
        }
      }
      const some = [list, own, new Foo(), Object.create(null), Object.defineProperty({}, "hidden", { value: 1 }), { [Symbol("x")]: 1 }];
      return some.map((item) => {
        const copy = structuredClone(item);
        return [copy, Object.keys(copy), Object.getPrototypeOf(copy) === (Array.isArray(copy) ? Array : Object).prototype];
      });
    },
    () => [Object(true), Object("text"), Object(5), Object(5n)].map((item) => [Object.prototype.toString.call(structuredClone(item)), structuredClone(item).valueOf(), structuredClone(item) !== item]),
    () => {
      const named = Object.assign(new Error("a"), { name: "Mine", code: "X" });
      const odd = Object.assign(new RangeError("b"), { name: "TypeError" });
      const caused = new SyntaxError("c", { cause: { list: [1] } });
      const own = new Error("d");
      own.cause = own;
      return [named, odd, caused, own, new EvalError(), new URIError("e"), new ReferenceError("f"), new AggregateError([], "g")].map((error) => {
        const copy = structuredClone(error);
        return [copy, Object.getPrototypeOf(copy).name, copy.stack === error.stack, Object.keys(copy), Object.hasOwn(copy, "message"), Object.hasOwn(copy, "cause")];
      });
    },
    () => {
      const memory = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]).buffer;
      const views = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array, BigInt64Array, BigUint64Array, DataView].map((Class) => new Class(memory, 8));
      const copies = structuredClone({ memory, views });
      new Uint8Array(copies.memory)[8] = 99;
      return [copies, copies.views.every((view) => view.buffer === copies.memory), new Uint8Array(memory)[8]];
    },
    () => {
      const shared = new SharedArrayBuffer(2);
      new Uint8Array(structuredClone({ shared }).shared)[0] = 7;
      return new Uint8Array(shared)[0];
    },
    () => {
      const moved = new Uint8Array([10, 20, 30]).buffer;
      const { view, buffer } = structuredClone({ view: new Uint8Array(moved, 1, 2), buffer: moved }, { transfer: [moved] });
      const used = each([{}, { transfer: [moved] }], (options) => structuredClone(moved, options));
      return [moved.detached, moved.byteLength, view, view.buffer === buffer, used, each([1], () => structuredClone(new Uint8Array(moved)))];
    },
    () => {
      const kept = new ArrayBuffer(2);
      const lists = [[kept, kept], [new Uint8Array(kept)], [{}], 5, null, undefined, new Set()];
      return [each(lists, (transfer) => structuredClone(1, { transfer })), each([1], () => structuredClone([kept, () => 1], { transfer: [kept] })), kept.byteLength];
    },
    () =>
      each(
        [
          () => 1,
          Symbol("x"),
          Object(Symbol("x")),
          { deep: [() => 1] },
          new Map([[1, () => 1]]),
          Promise.resolve(),
          new WeakMap(),
          new WeakSet(),
          new WeakRef({}),
          new FinalizationRegistry(() => {}),
          new URL("https://a.org"),
          new URLSearchParams(),
        ],
        (item) => structuredClone(item),
      ),
    () => [failure(() => structuredClone(Symbol("x")))[1], each([[], [undefined], [1, null], [1, 5], [1, {}]], (args) => structuredClone(...args))],
  ]));

// biome-ignore format: a table, one case per line
test("an abort reaches its listeners as in node", (t) =>
  sameAsNode(t, [
    () => {
      const controller = new AbortController();
      const { signal } = controller;
      const seen = [];
      const note = (name) =>
        function (event) {
          seen.push([name, this === signal, event.type, event.target === signal, signal.aborted]);
        };
      const [twice, removed, late] = [note("twice"), note("removed"), note("late")];
      const object = { handleEvent(event) { seen.push(["object", this === object, event.type]); } };
      signal.addEventListener("abort", twice);
      signal.onabort = note("replaced");
      signal.addEventListener("abort", twice, { once: true });
      signal.addEventListener("abort", object, { once: true });
      signal.addEventListener("other", note("other"));
      signal.addEventListener("abort", null);
      signal.addEventListener("abort", removed);
      signal.addEventListener("abort", () => signal.removeEventListener("abort", late));
      signal.addEventListener("abort", late);
      signal.removeEventListener("other", twice);
      signal.removeEventListener("abort", removed);
      signal.onabort = note("onabort");
      const before = [signal.aborted, signal.reason, typeof signal.onabort, signal === controller.signal, Object.keys(controller)];
      controller.abort("why");
      controller.abort("again");
      return [before, seen, signal.aborted, signal.reason, each([1], () => signal.throwIfAborted())];
    },
    () => {
      const { signal } = new AbortController();
      const initial = [signal.onabort, signal.throwIfAborted()];
      signal.onabort = () => 1;
      signal.onabort = undefined;
      return [initial, signal.onabort];
    },
    () => [undefined, null, "x"].map((reason) => AbortSignal.abort(reason)).map((signal) => [signal.aborted, signal.reason]),
    () => failure(() => AbortSignal.abort().throwIfAborted()),
  ]));

// biome-ignore format: a table, one case per line
test("timers and microtasks run in the order and with the arguments of node", (t) =>
  sameAsNode(t, [
    () => each([setTimeout, setInterval, setImmediate, queueMicrotask], (start) => each(["x", undefined], (callback) => start(callback))),
    () => each([clearTimeout, clearInterval, clearImmediate], (stop) => each([undefined, null, 0, 99999], (handle) => stop(handle))),
    async () => {
      const seen = [];
      const stopped = [setTimeout(() => seen.push("stopped"), 1), setInterval(() => seen.push("stopped"), 1), setImmediate(() => seen.push("stopped"))];
      clearTimeout(stopped[0]);
      clearInterval(stopped[1]);
      clearImmediate(stopped[2]);
      setImmediate((...args) => seen.push(args), 1, 2);
      queueMicrotask(() => seen.push("microtask"));
      Promise.resolve().then(() => seen.push("promise"));
      seen.push("script");
      await new Promise((resolve) => {
        let count = 0;
        const interval = setInterval(
          (...args) => {
            count += 1;
            seen.push([count, ...args]);
            if (count === 3) {
              clearInterval(interval);
              resolve();
            }
          },
          2,
          "a",
          "b",
        );
      });
      await new Promise((resolve) => setTimeout(resolve, 20, "ignored"));
      return [seen, await new Promise((resolve) => setTimeout(resolve, 0, "given"))];
    },
  ]));

// biome-ignore format: a table, one case per line
test("what the sandbox does otherwise than node: a Buffer stays one in a clone, and crypto says what it lacks", async (t) => {
  const runner = await startRunner(t);
  const { value } = await runner.run(`
    ${failure}
    const buffer = structuredClone({ buffer: Buffer.from("ab") }).buffer;
    const lacking = await crypto.subtle.encrypt({}, {}, new Uint8Array(1)).catch((e) => [e.name, e.code, e.message, e.detail]);
    const callbacks = [() => crypto.randomBytes(1, () => {}), () => crypto.randomInt(5, () => {}), () => crypto.randomInt(1, 5, () => {})];
    const uncloned = [new AbortController(), AbortSignal.abort(), new TextEncoder(), new TextDecoder(), crypto.createHash("sha1")];
    return [
      Buffer.isBuffer(buffer) && buffer.toString(),
      lacking,
      callbacks.map((run) => failure(run)[2]),
      uncloned.map((item) => failure(() => structuredClone(item))[0]),
    ];
  `);
  const noCallback = (name) => `crypto.${name} takes no callback in run_code: it returns its result`;
  assert.deepEqual(value, [
    "ab",
    ["NotSupportedError", "CAPABILITY_UNSUPPORTED", "CAPABILITY_UNSUPPORTED: crypto.subtle.encrypt is not supported in run_code sandbox", { method: "crypto.subtle.encrypt" }],
    [noCallback("randomBytes"), noCallback("randomInt"), noCallback("randomInt")],
    Array(5).fill("DataCloneError"),
  ]);
});
