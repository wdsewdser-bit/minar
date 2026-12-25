// What the h.* calls of a script send to the host, and what they give back.
import assert from "node:assert/strict";
import test from "node:test";
import { requests, startRunner, toolError } from "../helpers.mjs";

test("h.* calls go to the host, and a refused one throws with its code", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) => {
    if (tool === "h.read") return { path: args.path, rev_short: "abcd1234", content: "REAL_DATA" };
    if (tool === "h.write")
      throw toolError("PERMISSION_DENIED", "PERMISSION_DENIED: write blocked", { path: args.path });
    return { tool };
  });

  const { value } = await runner.run(`
    const f = await h.read("a.txt", { start: 1, end: 10 });
    const others = [
      await h.edit("a.txt", [{ start: 1, end: 1, old_anchor: "x", new_text: "y" }], { expected_rev: f.rev_short }),
      await h.grep("REAL", { glob: "*.txt" }),
      await h.glob("**/*.txt", { path: "." }),
      await h.bash("echo hi", { timeout_ms: 1000 }),
    ];
    const denied = await h.write("b.txt", "data").catch((e) => ({ code: e.code, message: e.message }));
    return { content: f.content, others: others.map((x) => x.tool), denied };
  `);
  assert.deepEqual(value, {
    content: "REAL_DATA",
    others: ["h.edit", "h.grep", "h.glob", "h.bash"],
    denied: { code: "PERMISSION_DENIED", message: "PERMISSION_DENIED: write blocked" },
  });
  assert.deepEqual(requests(runner), [
    ["h.read", { path: "a.txt", start: 1, end: 10 }],
    [
      "h.edit",
      {
        path: "a.txt",
        edits: [{ start: 1, end: 1, old_anchor: "x", new_text: "y" }],
        expected_rev: "abcd1234",
      },
    ],
    ["h.grep", { pattern: "REAL", glob: "*.txt" }],
    ["h.glob", { pattern: "**/*.txt", path: "." }],
    ["h.bash", { cmd: "echo hi", timeout_ms: 1000 }],
    ["h.write", { path: "b.txt", content: "data" }],
  ]);
});

test("h.read passes force on, so a script can get a large file whole", async (t) => {
  const runner = await startRunner(t, () => ({ content: "all" }));
  await runner.run("await h.read('a', { force: true, start: 2 }); return (await h.read('a')).content;");
  assert.deepEqual(requests(runner), [
    ["h.read", { path: "a", start: 2, force: true }],
    ["h.read", { path: "a" }],
  ]);
});

test("h.read_many sends all its reads in one call, in order", async (t) => {
  const runner = await startRunner(t, () => [{ content: "a" }, { content: "b" }]);
  const { value } = await runner.run("return (await h.read_many(['a',{path:'b',start:2,end:3}])).map(x=>x.content);");
  assert.deepEqual(value, ["a", "b"]);
  await runner.fails("INVALID_ARGUMENT", "return h.read_many([]);");
  assert.deepEqual(requests(runner), [["h.read_many", { reads: [{ path: "a" }, { path: "b", start: 2, end: 3 }] }]]);
});

test("only a rejected h.grep regex gets the String.raw hint; retry remains explicit", async (t) => {
  const parseError = "invalid regex pattern 'foo(': regex parse error:\n    foo(\nerror: unclosed group";
  let refusal = ["INVALID_ARGUMENT", parseError, { line: 1 }];
  const runner = await startRunner(t, ({ args }) => {
    if (args.pattern === String.raw`foo\(`) return { returned_count: 1 };
    throw toolError(...refusal);
  });
  const code = String.raw`await h.grep("foo\(");`;
  const { error } = await runner.fails("INVALID_ARGUMENT", code);
  assert.deepEqual(error.detail, { line: 1 });
  assert.ok(error.message.startsWith(`${parseError}\n`));
  const example = "await h.grep(String.raw`foo\\(`)";
  assert.ok(error.message.includes(example));
  assert.deepEqual(requests(runner), [["h.grep", { pattern: "foo(" }]]);
  assert.deepEqual((await runner.run(`return ${example}`)).value, { returned_count: 1 });

  for (const [errorCode, message, script] of [
    ["INVALID_ARGUMENT", "grep pattern must be non-empty", "await h.grep('')"],
    ["INVALID_ARGUMENT", "invalid regex pattern 'foo': Compiled regex exceeds size limit", code],
    ["PERMISSION_DENIED", parseError, code],
    ["INVALID_ARGUMENT", parseError, "await h.glob('foo(')"],
  ]) {
    refusal = [errorCode, message];
    const other = await runner.fails(errorCode, script);
    assert.ok(!other.error.message.includes("String.raw"), other.error.message);
  }
  assert.equal(runner.rpcCalls.length, 6);
});

test("h.sh delegates to h.bash once, keeps failure and both streams, rejects nested detach", async (t) => {
  const result = { status: "failed", exit_code: 7, stdout: "out\n", stderr: "err\n" };
  const runner = await startRunner(t, () => ({ ...result, output: "out\nerr" }));
  const { value } = await runner.run("return h.sh('check | tail', {cwd:'src', timeout_ms:750, pipefail:true});");
  assert.deepEqual(value, result);
  await runner.fails("INVALID_ARGUMENT", "return h.sh('check', {background:true});");
  assert.deepEqual(requests(runner), [
    ["h.bash", { cmd: "check | tail", cwd: "src", timeout_ms: 750, pipefail: true }],
  ]);
});

test("h.apply_patch takes the patch as text or as an object", async (t) => {
  const runner = await startRunner(t, () => ({ ok: true }));
  await runner.run(`
    const patch = "*** Begin Patch\\n*** End Patch";
    await h.apply_patch(patch);
    await h.apply_patch(patch, { partial: true });
    await h.apply_patch({ patch });
    await h.apply_patch({ patch, partial: true });
    await h.apply_patch({ patchText: patch, partial: false });
  `);
  const patch = "*** Begin Patch\n*** End Patch";
  assert.deepEqual(requests(runner), [
    ["h.apply_patch", { patch }],
    ["h.apply_patch", { patch, partial: true }],
    ["h.apply_patch", { patch }],
    ["h.apply_patch", { patch, partial: true }],
    ["h.apply_patch", { patch, partial: false }],
  ]);
});

test("h.daemon_start forwards persist and preserves existing options", async (t) => {
  const runner = await startRunner(t, () => ({ state: "running" }));
  const { value } = await runner.run(`
    await h.daemon_start("persistent", "serve", {
      cwd: "site", shell: "sh", max_log_lines: 40, port: 5000, persist: true,
    });
    await h.daemon_start("temporary", "serve", { persist: false });
    return await h.daemon_start("default", "serve");
  `);
  assert.deepEqual(value, { state: "running" });
  const options = { cwd: "site", shell: "sh", max_log_lines: 40, port: 5000, persist: true };
  assert.deepEqual(requests(runner), [
    ["h.daemon_start", { id: "persistent", cmd: "serve", ...options }],
    ["h.daemon_start", { id: "temporary", cmd: "serve", persist: false }],
    ["h.daemon_start", { id: "default", cmd: "serve" }],
  ]);
});

test("h.browser hands its steps to the host and returns the answer", async (t) => {
  const answer = { completed: [{ step: 0 }], error: null };
  const runner = await startRunner(t, () => answer);
  const { value } = await runner.run('return await h.browser([{action:"open",url:"about:blank"}]);');
  assert.deepEqual(value, answer);
  assert.deepEqual(requests(runner), [["h.browser", { steps: [{ action: "open", url: "about:blank" }] }]]);
});

test("h.history and h.ledger pass their arguments on, and a refused change throws", async (t) => {
  const runner = await startRunner(t, ({ tool, args }) => {
    if (args.action === "delete") {
      throw toolError("PERMISSION_DENIED", "readonly session blocks ledger mutations", { action: "delete" });
    }
    return { tool, args };
  });
  const { value } = await runner.run(`
    return [
      await h.history({ action: "search", query: "auth", limit: 5 }),
      await h.history("shorthand query"),
      await h.history({ action: "read", seq: 42 }),
      await h.history(),
      await h.ledger({ action: "get", kind: "fact" }),
      await h.ledger({ action: "upsert", kind: "plan", content: "step 1", is_pinned: true }),
      await h.ledger(),
      await h.ledger({ action: "delete", note_id: "n1" }).catch((e) => [e instanceof Error, e.code, e.detail]),
    ];
  `);
  const answered = [
    ["h.history", { action: "search", query: "auth", limit: 5 }],
    ["h.history", { action: "search", query: "shorthand query" }],
    ["h.history", { action: "read", seq: 42 }],
    ["h.history", {}],
    ["h.ledger", { action: "get", kind: "fact" }],
    ["h.ledger", { action: "upsert", kind: "plan", content: "step 1", is_pinned: true }],
    ["h.ledger", {}],
  ];
  assert.deepEqual(value, [
    ...answered.map(([tool, args]) => ({ tool, args })),
    [true, "PERMISSION_DENIED", { action: "delete" }],
  ]);
  assert.deepEqual(requests(runner), [...answered, ["h.ledger", { action: "delete", note_id: "n1" }]]);
});
