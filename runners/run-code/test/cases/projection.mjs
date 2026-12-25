// What is left out when a script prints or returns a result of h.read or h.bash: only what the rest says as well.
import assert from "node:assert/strict";
import test from "node:test";
import { projectToolResult } from "../../model_view.mjs";
import { startRunner, toolError } from "../helpers.mjs";

const readResult = (overrides) => ({
  path: "sample.rs",
  start_line: 3,
  end_line: 6,
  total_lines: 8,
  content: "first\r\n\r\n  中文: value\nlast",
  rev_short: "12345678",
  numbered_content: "3: first\n4: \n5:   中文: value\n6: last",
  ...overrides,
});

const bashResult = (overrides) => ({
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
});

const without = (value, ...keys) => Object.fromEntries(Object.entries(value).filter(([key]) => !keys.includes(key)));

test("a script sees the whole result; what it prints or returns says nothing twice", async (t) => {
  const read = readResult();
  const bash = bashResult({
    warnings: ["first warning", "second warning"],
    output: "build complete\nlint notice\n[warning: first warning]\n[warning: second warning]",
  });
  const runner = await startRunner(t, ({ tool }) => (tool === "h.read" ? read : bash));
  const inScript = await runner.run(`
    const r = await h.read("sample.rs");
    const b = await h.bash("echo ok");
    return {
      fields: [r.content, b.stdout, b.stderr, b.output],
      keys: [Object.keys(r), Object.keys(b)],
      copies: [{ ...r }, { ...b }],
      json: JSON.stringify(r),
    };
  `);
  assert.deepEqual(inScript.value, {
    fields: [read.content, bash.stdout, bash.stderr, bash.output],
    keys: [Object.keys(read), Object.keys(bash)],
    copies: [read, bash],
    json: JSON.stringify(read),
  });

  const shortRead = without(read, "content");
  const shortBash = {
    job_id: "test-job",
    status: "succeeded",
    exit_code: 0,
    output: bash.output,
    warnings: bash.warnings,
  };
  assert.deepEqual((await runner.run('return await h.read("sample.rs");')).value, shortRead);
  const { value, logs } = await runner.run(`
    const r = await h.read("sample.rs");
    const b = await h.bash("echo ok");
    console.log(r);
    console.log({ r: b });
    console.log(b.stdout);
    return { a: [{ r: b }], read: r, whole: [typeof r.content, typeof b.stdout] };
  `);
  assert.deepEqual(value, { a: [{ r: shortBash }], read: shortRead, whole: ["string", "string"] });
  assert.deepEqual([JSON.parse(logs[0]), JSON.parse(logs[1]), logs[2]], [shortRead, { r: shortBash }, bash.stdout]);
});

test("only results of the host are shortened, also when they come in parallel", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) =>
    tool === "h.read" ? readResult({ path: args.path }) : bashResult({ job_id: args.cmd }),
  );
  const { value } = await runner.run(`
    const [r1, r2, b1, b2] = await Promise.all([h.read("a.rs"), h.read("b.rs"), h.bash("ok1"), h.bash("ok2")]);
    return { r1, r2, b1, b2, own: ${JSON.stringify(readResult())} };
  `);
  assert.deepEqual([value.r1.path, value.r2.path, value.b1.job_id, value.b2.job_id], ["a.rs", "b.rs", "ok1", "ok2"]);
  for (const key of ["r1", "r2"]) assert.equal("content" in value[key], false);
  for (const key of ["b1", "b2"]) assert.equal("stdout" in value[key], false);
  assert.deepEqual(value.own, readResult());
});

test("a failed, cut or compressed command keeps the streams the summary leaves out", async (t) => {
  const results = {
    failed: bashResult({ status: "failed", exit_code: 1, output: "err summary" }),
    silent: bashResult({ status: "failed", exit_code: 1, stdout: "", stderr: "", output: "exit code 1" }),
    timedOut: bashResult({ status: "timed_out", timed_out: true }),
    cancelled: bashResult({ status: "cancelled", cancelled: true }),
    truncated: bashResult({ stdout_truncated: true }),
    lossy: bashResult({ stderr_lossy: true }),
    compressed: bashResult({ compressed: true, output: "build [folded]" }),
    onlyOutput: bashResult({ stderr: "", output: "build complete" }),
    onlyErrors: bashResult({ stdout: "", output: "lint notice" }),
  };
  const runner = await startRunner(t, ({ args }) => {
    if (args.cmd === "denied") throw toolError("PERMISSION_DENIED", "command denied");
    return results[args.cmd];
  });
  const { value } = await runner.run(`
    const shown = {};
    for (const cmd of ${JSON.stringify(Object.keys(results))}) shown[cmd] = await h.bash(cmd);
    return shown;
  `);
  const keys = (view) => Object.keys(view).filter((key) => !["job_id", "status", "exit_code"].includes(key));
  assert.deepEqual(Object.fromEntries(Object.entries(value).map(([cmd, view]) => [cmd, keys(view)])), {
    failed: ["stdout", "stderr"],
    silent: ["stdout", "stderr", "output"],
    timedOut: ["timed_out", "stdout", "stderr"],
    cancelled: ["cancelled", "stdout", "stderr"],
    truncated: ["stdout_truncated", "output"],
    lossy: ["stderr_lossy", "output"],
    compressed: ["compressed", "stdout", "stderr", "output"],
    onlyOutput: ["output"],
    onlyErrors: ["output"],
  });
  await runner.fails("PERMISSION_DENIED", 'await h.bash("denied");');
});

test("what a script changed in a result is shown", async (t) => {
  const runner = await startRunner(t, ({ tool }) => (tool === "h.read" ? readResult() : bashResult()));
  const { value, logs } = await runner.run(`
    const changed = await h.read("sample.rs");
    changed.content = "MODIFIED BY SCRIPT";
    const command = await h.bash("ok");
    command.stdout = "MODIFIED STDOUT";
    const noted = await h.read("sample.rs");
    noted.userNote = "keep-me";
    const custom = await h.read("sample.rs");
    custom.toJSON = () => ({ custom: custom.content });
    for (const x of [changed, noted, custom]) console.log(x);
    return { changed, noted, custom, command };
  `);
  const shown = {
    changed: readResult({ content: "MODIFIED BY SCRIPT" }),
    noted: { ...without(readResult(), "content"), userNote: "keep-me" },
    custom: { custom: readResult().content },
  };
  assert.deepEqual(without(value, "command"), shown);
  assert.equal(value.command.stdout, "MODIFIED STDOUT");
  assert.deepEqual(
    logs.map((line) => JSON.parse(line)),
    Object.values(shown),
  );
});

test("what cannot be JSON can be logged but not returned", async (t) => {
  const runner = await startRunner(t, () => readResult());
  const { logs, error } = await runner.fails(
    "SERIALIZATION_ERROR",
    `const r = await h.read("sample.rs"); r.self = r; console.log(r);
     const no = () => { throw 1; }; console.log({ toJSON: no, toString: no }); return r;`,
  );
  assert.deepEqual(logs, ["[object Object]", "[Unformattable]"]);
  assert.match(error.message, /circular structure[\s\S]*'self'/);
});

test("the projection leaves values alone that it does not understand", () => {
  assert.equal(projectToolResult("h.read", null), null);
  assert.deepEqual(projectToolResult("h.read", [1, 2]), [1, 2]);
  assert.equal(projectToolResult("h.grep", readResult()).content, readResult().content);

  const bareCr = readResult({ content: "first\n\n  中文: value\nlast\r" });
  assert.equal(projectToolResult("h.read", bareCr).content, bareCr.content);
  assert.equal(projectToolResult("h.read", readResult({ content: "", numbered_content: "3: fn a()" })).content, "");

  for (const unclear of [{ warnings: null }, { stdout: "\r\n", stderr: "\n", output: "" }]) {
    assert.equal(typeof projectToolResult("h.bash", bashResult(unclear)).stdout, "string");
  }
});

test("a read leaves out an outline that repeats the lines, and the long form of the revision", () => {
  const symbols = {
    content: "",
    numbered_content: "3: fn a() {\n9: fn b() {",
    outline: [
      { line: 3, text: "fn a() {" },
      { line: 9, text: "fn b() {" },
    ],
  };
  const kept = (overrides) => {
    const view = projectToolResult("h.read", readResult({ blake3: `12345678${"0".repeat(56)}`, ...overrides }));
    return ["content", "outline", "blake3"].filter((key) => key in view);
  };
  assert.deepEqual(kept({}), []);
  assert.deepEqual(kept({ content: `${readResult().content}\n` }), []);
  assert.deepEqual(kept(symbols), ["content"]);
  assert.deepEqual(kept({ ...symbols, outline: symbols.outline.slice(1) }), ["content", "outline"]);
  assert.deepEqual(kept({ blake3: "0".repeat(64) }), ["blake3"]);
  // The outline of an empty file, and a result whose text the script took out.
  assert.deepEqual(kept({ content: "", numbered_content: "", start_line: 1, end_line: 0 }), ["content"]);
  assert.deepEqual(kept({ content: undefined }), ["content"]);
});
