// What a script shows of the results of tools: text for one that it prints or returns as it is, and in other values only
// what the rest of a result of h.read or h.bash does not say as well.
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

/** The text of `readResult()`. */
const READ_TEXT = "sample.rs 3-6/8 rev 12345678\n3: first\n4: \n5:   中文: value\n6: last";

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
  const { value, logs } = await runner.run(`
    const r = await h.read("sample.rs");
    const b = await h.bash("echo ok");
    console.log({ r: b });
    console.log(b.stdout);
    return { a: [{ r: b }], read: r, whole: [typeof r.content, typeof b.stdout] };
  `);
  assert.deepEqual(value, { a: [{ r: shortBash }], read: shortRead, whole: ["string", "string"] });
  assert.deepEqual([JSON.parse(logs[0]), logs[1]], [{ r: shortBash }, bash.stdout]);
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
  assert.deepEqual(logs, [
    `${READ_TEXT}\n{"content":"MODIFIED BY SCRIPT"}`,
    `${READ_TEXT}\n{"userNote":"keep-me"}`,
    JSON.stringify(shown.custom),
  ]);
});

test("a result that a script prints or returns as it is becomes text", async (t) => {
  const match = (path, line, text, around) => ({ path, line, text, rev_short: "12345678", ...around });
  const found = (matches, more) => ({ matches, returned_count: matches.length, truncated: false, ...more });
  const files = (names, more) => ({ files: names, returned_count: names.length, truncated: false, ...more });
  const outline = [{ line: 3, text: "fn a() {" }];
  const around = (before, after) => ({
    before: before.map(([line, text]) => ({ line, text })),
    after: after.map(([line, text]) => ({ line, text })),
  });
  const failed = { status: "failed", exit_code: 3, output: "error: picked", evidence_hint: "h.evidence_slice(...)" };
  let result;
  const runner = await startRunner(t, () => result);
  for (const [call, value, text] of [
    ["read", readResult(), READ_TEXT],
    [
      "read",
      readResult({ content: "", numbered_content: "3: fn a() {", outline }),
      "sample.rs symbols of 8 lines rev 12345678\n3: fn a() {",
    ],
    ["read", readResult({ total_lines: 0, content: "", numbered_content: "" }), "sample.rs is empty rev 12345678"],
    [
      "read",
      readResult({ content: "a", numbered_content: "3: a", output_truncated: true, hint: "Middle omitted" }),
      "sample.rs 3-6/8 rev 12345678\n3: a\n[Middle omitted]",
    ],
    [
      "grep",
      found([match("a.rs", 1, "  one"), match("b.rs", 3, "x".repeat(300)), match("a.rs", 9, "two\r")]),
      `a.rs\n1:   one\n9: two\nb.rs\n3: ${"x".repeat(200)}…`,
    ],
    [
      "grep",
      found([
        match("a.rs", 5, "hit", around([[4, "{"]], [[6, "hit too"]])),
        match("a.rs", 6, "hit too", around([[5, "hit"]], [[7, "}"]])),
        match("a.rs", 20, "far", around([], [])),
      ]),
      "a.rs\n4- {\n5: hit\n6: hit too\n7- }\n--\n20: far",
    ],
    [
      "grep",
      found([], { truncated: true, skipped: ["a", "b", "c", "d"].map((path) => ({ path, reason: "binary" })) }),
      "[no matches]\n[the search stopped after 0 matches]\n[4 files skipped: a (binary), b (binary), c (binary), …]",
    ],
    [
      "grep",
      found([match("a.rs", 1, "a"), ...Array.from({ length: 50 }, (_, i) => match("b.rs", i, "x".repeat(190)))]),
      "a.rs\n1: a\n[50 more matches in other files not shown]",
    ],
    ["glob", files(["a.rs", "b.rs"], { truncated: true }), "a.rs\nb.rs\n[the search stopped after 2 files]"],
    ["glob", files([]), "[no files]"],
    ["bash", bashResult(), "build complete\nlint notice"],
    ["bash", bashResult({ stdout: "", stderr: "", output: "" }), "[no output]"],
    // The gateway's short form of a command that went well stays out of it.
    ["bash", bashResult({ compressed: true, output: "build [folded]" }), "build complete\nlint notice"],
    [
      "bash",
      bashResult({ ...failed, warnings: ["slow"] }),
      "[failed, exit 3]\nbuild complete\nlint notice\n[warning: slow]",
    ],
    [
      "bash",
      bashResult({ ...failed, stdout: "long\n".repeat(1000) }),
      "[failed, exit 3]\nerror: picked\n[h.evidence_slice(...)]",
    ],
    [
      "bash",
      bashResult({ status: "timed_out", timed_out: true, exit_code: null }),
      "[timed_out]\nbuild complete\nlint notice",
    ],
    ["bash", bashResult({ stderr_lossy: true }), 'build complete\nlint notice\n{"stderr_lossy":true}'],
  ]) {
    result = value;
    // h.sh gives a part of the result of h.bash, but not all of its flags.
    for (const tool of call === "bash" && !value.stderr_lossy ? ["bash", "sh"] : [call]) {
      const shown = await runner.run(`console.log(await h.${tool}("x")); return h.${tool}("x");`);
      assert.deepEqual([shown.logs, shown.value], [[text], text], tool);
    }
  }

  // One file alone may be too much as well.
  result = found(Array.from({ length: 100 }, (_, i) => match("a.rs", i, "x".repeat(190))));
  const { value } = await runner.run('return h.grep("x");');
  assert.ok(value.length < 8_100 && value.endsWith("x\n[a.rs has more, use a narrower pattern]"), value.slice(-90));

  result = { path: "a.png", media_type: "image/png" };
  assert.deepEqual((await runner.run('return h.read("a.png");')).value, result);
});

test("results in a list and beside other values are text as well", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) =>
    tool === "h.read_many" ? args.reads.map(({ path }) => readResult({ path })) : bashResult(),
  );
  const { value, logs } = await runner.run(`
    const all = await Promise.all([h.read_many(["sample.rs", "b.rs"]), h.sh("ok")]);
    console.log(all);
    console.log("checked", all[1], "in", 3);
    const own = [];
    own.push(own);
    console.log([], own, [all[1], "text"]);
    return [all[1], await h.bash("ok")];
  `);
  const output = "build complete\nlint notice";
  assert.deepEqual(logs.slice(0, 2), [
    [READ_TEXT, READ_TEXT.replace("sample.rs", "b.rs"), output].join("\n\n"),
    `checked\n${output}\nin 3`,
  ]);
  assert.match(logs[2], /^\[\] {2}\[\{"status":"succeeded",.*\},"text"\]$/);
  assert.equal(value, `${output}\n\n${output}`);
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
