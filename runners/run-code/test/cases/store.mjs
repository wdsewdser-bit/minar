// store and load: the one thing that a script leaves for the next.
import assert from "node:assert/strict";
import test from "node:test";
import { startRunner } from "../helpers.mjs";

test("a later script gets a copy of what an earlier one has stored", async (t) => {
  const runner = await startRunner(t);
  const { value } = await runner.run(`
    store("check", "npm test && git diff --stat");
    store("seen", { files: ["a", "b"], count: 2, none: null });
    store("", 0);
    const seen = load("seen");
    seen.files.push("c");
    return [load("seen"), load("missing")];
  `);
  assert.deepEqual(value, [{ files: ["a", "b"], count: 2, none: null }, null]);
  const later = await runner.run(`return [load("check"), load("seen").files, load(""), typeof load("missing")];`);
  assert.deepEqual(later.value, ["npm test && git diff --stat", ["a", "b"], 0, "undefined"]);
  await runner.run(`store("seen", 1); store("check", undefined); store("never there");`);
  assert.deepEqual(runner.stored, { seen: "1", "": "0" });
});

test("a function is stored as its source, and runs in the sandbox of the script that loads it", async (t) => {
  const runner = await startRunner(t, ({ args }) => ({ status: "succeeded", stdout: `ran ${args.cmd}`, stderr: "" }));
  await runner.run(`
    store("run", async (cmd) => (await h.sh(cmd)).output);
    store("twice", async function (cmd) { const run = load("run"); return [await run(cmd), await run(cmd)]; });
    store("tools", { async say(text) { console.log(text); return this.suffix; }, suffix: "!", deep: [(n) => n + 1] });
    store("Point", class { constructor(x) { this.x = x; } });
    store("text", "async (cmd) => (await h.sh(cmd)).output");
  `);
  const { value, logs } = await runner.run(`
    const { say, suffix, deep } = load("tools");
    return [
      await load("run")("ls"),
      await load("twice")("pwd"),
      await load("tools").say("hello"),
      deep[0](1),
      new (load("Point"))(3).x,
      load("run") instanceof Function,
      await eval(load("run"))("a"),
      await eval(load("text"))("b"),
    ];
  `);
  assert.deepEqual(value, ["ran ls", ["ran pwd", "ran pwd"], "!", 2, 3, true, "ran a", "ran b"]);
  assert.deepEqual(logs, ["hello"]);
});

test("a value that would not come back is refused, and nothing changes", async (t) => {
  const runner = await startRunner(t, () => ({}));
  await runner.run(`store("kept", 1);`);
  for (const [value, reason] of [
    ["h.glob('*')", /store\("kept"\): the value is a Promise, so await it first/],
    ["{ files: new Map() }", /a Map or a Set does not fit into JSON/],
    ["Math.max", /has no source to keep, because it is built in or bound/],
    ["(() => 1).bind(null)", /has no source to keep/],
    ["10n", /BigInt/],
  ]) {
    const { error } = await runner.fails("TypeError", `store("kept", ${value});`);
    assert.match(error.message, reason, value);
  }
  const { error } = await runner.fails(
    "RangeError",
    `store("kept", "x".repeat(200_000)); store("more", "x".repeat(70_000));`,
  );
  assert.match(
    error.message,
    /^store\("more"\): the stored values would take 270\d\d\d characters, the limit is 262144/,
  );
  assert.deepEqual(Object.keys(runner.stored), ["kept"]);
});

test("what a script stored is kept however it ends", async (t) => {
  const runner = await startRunner(t);
  await runner.fails("Error", `store("a", 1); throw new Error("later");`);
  await runner.fails("TIMEOUT", `store("b", 2); await null; while (true) {}`, 300);
  assert.deepEqual(
    (await runner.run(`setTimeout(() => store("late", 1), 0); return [load("a"), load("b")];`)).value,
    [1, 2],
  );
  assert.deepEqual(runner.stored, { a: "1", b: "2" });
});

test("an error in a stored function names the function and its line", async (t) => {
  const runner = await startRunner(t);
  await runner.run(`store("my check", async (list) => {\n  return list.length + missing;\n});`);
  const { error } = await runner.fails("ReferenceError", `await load("my check")([]);`);
  assert.equal(error.message, "missing is not defined");
  assert.match(error.stack, /my%20check\.stored\.mjs:2:\d+/);
  assert.match(error.stack, /run_code\.mjs:1:\d+/);
  assert.doesNotMatch(error.stack, /bootstrap/);
});
