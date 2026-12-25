// The logs, the value and the error of a call, and their limits.
import assert from "node:assert/strict";
import test from "node:test";
import { startRunner, toolError } from "../helpers.mjs";

const MAX_LOG_CHARS = 256 * 1024;

test("logs within the limits come without counts of dropped lines", async (t) => {
  const runner = await startRunner(t);
  const res = await runner.run('console.log("hello"); console.error("warn-or-err"); return 42;');
  assert.equal(res.value, 42);
  assert.deepEqual(res.logs, ["hello", "[error] warn-or-err"]);
  for (const key of ["logs_truncated", "dropped_log_calls", "dropped_error_calls"]) assert.equal(key in res, false);
});

test("lines after the 500th are dropped and counted, errors on their own", async (t) => {
  const runner = await startRunner(t);
  const res = await runner.run(`
    for (let i = 0; i < 500; i++) console.log("L" + i);
    console.log("DROPPED_LOG");
    console.error("TAIL_ERROR");
    return "done";
  `);
  assert.equal(res.value, "done");
  assert.equal(res.logs.length, 500);
  assert.deepEqual([res.logs_truncated, res.dropped_log_calls, res.dropped_error_calls], [true, 2, 1]);
});

test("the line that goes over the limit of characters is cut, those after it are dropped", async (t) => {
  const runner = await startRunner(t);
  const single = await runner.run('console.log("a".repeat(2 * 1024 * 1024)); return "ok";');
  assert.deepEqual(
    single.logs.map((line) => line.length),
    [MAX_LOG_CHARS],
  );
  assert.deepEqual([single.logs_truncated, single.dropped_log_calls, single.dropped_error_calls], [true, 0, 0]);

  const several = await runner.run(`
    console.log("hello");
    console.warn("b".repeat(1024 * 1024));
    console.error("after-budget");
    return "ok";
  `);
  assert.equal(several.logs.length, 2);
  assert.equal(several.logs[0], "hello");
  assert.ok(several.logs[1].startsWith("[warn] "));
  assert.equal(several.logs[0].length + several.logs[1].length, MAX_LOG_CHARS);
  assert.deepEqual([several.logs_truncated, several.dropped_log_calls, several.dropped_error_calls], [true, 1, 1]);
});

test("a call with live logs sends each line while it runs, long ones cut", async (t) => {
  const runner = await startRunner(t, () => runner.liveLogs.length);
  const code = 'console.log("one"); console.log("x".repeat(3000)); return await h.read("a.txt");';
  const quiet = await runner.exec("quiet", code);
  assert.deepEqual([quiet.value, runner.liveLogs], [0, []]);

  const live = await runner.exec("live", code, 10_000, { live_logs: true });
  assert.equal(live.value, 2, "both lines came before the tool call");
  assert.deepEqual(
    runner.liveLogs.map((line) => [line.call_id, line.text]),
    [
      ["live", "one"],
      ["live", "x".repeat(2048)],
    ],
  );
  assert.deepEqual(live.logs, quiet.logs);
});

test("a script returns null for what JSON cannot say, and a note for more than fits", async (t) => {
  const runner = await startRunner(t);
  for (const nothing of ["", "undefined", "() => 1", 'Symbol("s")']) {
    assert.equal((await runner.run(`return ${nothing};`)).value, null, nothing);
  }
  const { value } = await runner.run("return '中'.repeat(100000);");
  assert.equal(value.truncated, true);
  assert.equal(value.original_bytes, 300002);
  assert.equal((await runner.run("return 'ok';")).value, "ok");
});

test("lone surrogates leave the runner as U+FFFD instead of unparsable JSON", async (t) => {
  const runner = await startRunner(t, ({ args }) => args);
  const rawLines = [];
  runner.rl.on("line", (line) => rawLines.push(line));
  const res = await runner.run(String.raw`
    const half = "ok 😀".slice(0, 4);
    console.log(half);
    console.log("tail " + "😀".slice(1) + " 😀 " + "\\ud83d \\\\ud83d");
    const echoed = await h.write("a.txt", half);
    return { [half]: half, echoed };
  `);
  assert.deepEqual(res.logs, ["ok \uFFFD", "tail \uFFFD 😀 \\ud83d \\\\ud83d"]);
  assert.deepEqual(res.value, { "ok \uFFFD": "ok \uFFFD", echoed: { path: "a.txt", content: "ok \uFFFD" } });
  // serde_json rejects a \udXXX escape that is not half of a pair, and the whole line with it.
  assert.ok(rawLines.length > 0);
  for (const line of rawLines) assert.doesNotMatch(line, /(?<!\\)(?:\\\\)*\\ud[89a-f]/i);
});

test("an error has its own code, or else its name, and brings its details as data", async (t) => {
  const runner = await startRunner(t);
  for (const [thrown, code, message, detail] of [
    ['Object.assign(new TypeError("a"), { code: "E_OWN", detail: { path: "x" } })', "E_OWN", "a", { path: "x" }],
    ['Object.assign(new TypeError("b"), { code: 5, detail: 5n })', "TypeError", "b", "5"],
    ['{ name: "", toString: () => "c" }', "EXEC_ERROR", "c", undefined],
    [
      'Object.defineProperty(new Error("d"), "message", { get() { throw 1; } })',
      "Error",
      "execution failed",
      undefined,
    ],
    ['"e"', "EXEC_ERROR", "e", undefined],
    ["null", "EXEC_ERROR", "null", undefined],
  ]) {
    const { error } = await runner.fails(code, `throw ${thrown};`);
    assert.deepEqual([error.message, error.detail], [message, detail], thrown);
  }
});

test("an error names the line of the script, without the frames of the runner", async (t) => {
  const runner = await startRunner(t, () => {
    throw toolError("NOT_FOUND", "no such file");
  });
  const thrown = await runner.exec("thrown", 'const f = () => {\n  throw new Error("boom\\n    at home");\n};\nf();');
  assert.equal(thrown.error.message, "boom\n    at home");
  assert.equal(thrown.error.stack, "at f (run_code.mjs:2:9)\nat run_code.mjs:4:1");

  const syntax = await runner.fails("SYNTAX_ERROR", "const a = 1;\nconst b = ;\nreturn a;");
  assert.equal(syntax.error.stack, "run_code.mjs:2\nconst b = ;\n          ^");

  const refused = await runner.fails("NOT_FOUND", 'const path = "a.txt";\nawait h.read(path);');
  assert.equal(refused.error.stack, "at run_code.mjs:2:9");

  // This one closes the function that the runner puts around it.
  const outside = await runner.fails("Error", '}); throw new Error("out"); (async () => {');
  assert.equal(outside.error.message, "out");

  // A printed error keeps its text as well, even where that looks like a frame.
  const printed = await runner.run(`
    console.log(new Error("boom\\n    at home"));
    console.log(Object.assign(new Error("no frames"), { stack: "Error: no frames" }));
  `);
  assert.deepEqual(printed.logs, ["Error: boom\n    at home\n    at run_code.mjs:2:17", "Error: no frames"]);
});
