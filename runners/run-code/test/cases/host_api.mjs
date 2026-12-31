// What the h.* calls of a script send to the host, and what they give back.
import assert from "node:assert/strict";
import test from "node:test";
import { requests, startRunner, toolError } from "../helpers.mjs";

/** What each call sends: every option that its tool has, and none that it does not have. */
const SENT = {
  'h.read("a")': { path: "a" },
  'h.read("a", { start: 1, end: 2, outline_only: 1, force: 1, other: 1 })': {
    path: "a",
    start: 1,
    end: 2,
    outline_only: true,
    force: true,
  },
  'h.read("a", { outline_only: false })': { path: "a", outline_only: false },
  'h.read_many(["a", { path: "b", start: 2, end: 3 }])': { reads: [{ path: "a" }, { path: "b", start: 2, end: 3 }] },
  'h.grep("x")': { pattern: "x" },
  'h.grep("x", { path: "src", glob: "*.rs", context_lines: 2, max_matches: 9, other: 1 })': {
    pattern: "x",
    path: "src",
    glob: "*.rs",
    context_lines: 2,
    max_matches: 9,
  },
  'h.glob("*")': { pattern: "*" },
  'h.glob("*", { path: "src", max_files: 9, other: 1 })': { pattern: "*", path: "src", max_files: 9 },

  'h.edit("a", [{ start: 1 }])': { path: "a", edits: [{ start: 1 }] },
  'h.edit("a", [], "r1")': { path: "a", edits: [], expected_rev: "r1" },
  'h.edit("a", [], { expected_rev: "r1", other: 1 })': { path: "a", edits: [], expected_rev: "r1" },
  'h.edit({ path: "a", edits: [], expected_rev: "r1", other: 1 })': {
    path: "a",
    edits: [],
    expected_rev: "r1",
    _object_overload: true,
  },
  'h.write("a", "x")': { path: "a", content: "x" },
  'h.write("a", "x", { expected_rev: "r1", force: 1, kept: ["k"], other: 1 })': {
    path: "a",
    content: "x",
    expected_rev: "r1",
    force: true,
    kept: ["k"],
  },
  'h.apply_patch("p")': { patch: "p" },
  'h.apply_patch("p", { partial: 1, other: 1 })': { patch: "p", partial: true },
  'h.apply_patch({ patch: "p" }, { partial: true })': { patch: "p", partial: true },
  'h.apply_patch({ patchText: "p", partial: false, other: 1 })': { patch: "p", partial: false },
  'h.patch_proof({ target: "t" })': { target: "t" },
  "h.patch_proof()": {},

  'h.bash("ls")': { cmd: "ls" },
  'h.bash("ls", { cwd: "src", timeout_ms: 5, shell: "sh", pipefail: true, background: false, other: 1 })': {
    cmd: "ls",
    cwd: "src",
    timeout_ms: 5,
    shell: "sh",
    pipefail: true,
  },
  'h.sh("ls", { cwd: "src" })': { cmd: "ls", cwd: "src" },
  'h.daemon_start("d", "serve")': { id: "d", cmd: "serve" },
  'h.daemon_start("d", "serve", { cwd: "src", shell: "sh", max_log_lines: 4, port: 5, ready_timeout_ms: 6, persist: false, other: 1 })':
    { id: "d", cmd: "serve", cwd: "src", shell: "sh", max_log_lines: 4, port: 5, ready_timeout_ms: 6, persist: false },
  'h.daemon_logs("d")': { id: "d" },
  'h.daemon_logs("d", { lines: 5, other: 1 })': { id: "d", lines: 5 },
  'h.daemon_stop("d")': { id: "d" },

  'h.evidence_slice("blob")': { handle: "blob" },
  'h.evidence_slice("blob", 5, 10)': { handle: "blob", offset: 5, limit: 10 },
  'h.evidence_slice("blob", { anchor: "a", offset: 5, limit: 10, other: 1 })': {
    handle: "blob",
    anchor: "a",
    offset: 5,
    limit: 10,
  },
  'h.evidence_slice({ handle: "blob", anchor: "a", offset: 5, limit: 10, other: 1 })': {
    handle: "blob",
    anchor: "a",
    offset: 5,
    limit: 10,
  },
  'h.evidence_slice({ ref: "blob", blake3: "00" })': { ref: "blob" },
  'h.evidence_slice({ blake3: "00", bytes: 9 }, 5)': { handle: { blake3: "00", bytes: 9 }, offset: 5 },
  "h.evidence_slice({ limit: 10 })": { limit: 10 },
  'h.verify_targets(["a"], 5)': { targets: ["a"], timeout_ms: 5 },
  'h.verify_targets("a")': { targets: "a" },
  'h.verify_targets({ targets: ["a"], timeout_ms: 5 })': { targets: ["a"], timeout_ms: 5 },
  "h.subagent_wait()": {},
  'h.subagent_wait({ names: ["n"], mode: "all", timeout_ms: 5, other: 1 })': {
    names: ["n"],
    mode: "all",
    timeout_ms: 5,
  },
  "h.session_logs()": {},
  'h.session_logs({ limit: 5, only_errors: true, keyword: "k", other: 1 })': {
    limit: 5,
    only_errors: true,
    keyword: "k",
  },
  "h.ledger()": {},
  "h.ledger([])": {},
  'h.ledger({ action: "get", kind: "fact" })': { action: "get", kind: "fact" },
  "h.history()": {},
  "h.history([])": {},
  'h.history("auth")': { action: "search", query: "auth" },
  'h.history({ action: "read", seq: 42 })': { action: "read", seq: 42 },
  'h.job({ job_id: "j", action: "wait", wait_ms: 5 })': { job_id: "j", action: "wait", wait_ms: 5 },
  'h.context({ action: "status" })': { action: "status" },
  'h.ledger_append({ task_id: "t", text: "done" })': { task_id: "t", text: "done" },
  "h.ledger_read()": {},
  'h.browser([{ action: "open" }])': { steps: [{ action: "open" }] },
  'h.web_search("q", { days: 7 })': { query: "q", days: 7 },
  'h.web_search({ query: "q" })': { query: "q" },
  'h.web_open("https://a.example/", { find: "x" })': { url: "https://a.example/", find: "x" },
  'h.image_gen({ prompt: "p" })': { prompt: "p" },
  'h.makefun_deliver({ title: "t" })': { title: "t" },
};

test("each h.* call sends its arguments to its tool and resolves with the answer", async (t) => {
  const runner = await startRunner(t, ({ req_id }) => [{ answer: req_id }]);
  const calls = Object.keys(SENT).filter((call) => !call.startsWith("h.sh("));
  const { value } = await runner.run(`return Promise.all([${calls}]);`);
  assert.deepEqual(
    value,
    runner.rpcCalls.map(({ req_id }) => [{ answer: req_id }]),
  );
  const nameOf = (call) => call.slice(0, call.indexOf("("));
  assert.deepEqual(
    requests(runner),
    calls.map((call) => [nameOf(call), SENT[call]]),
  );
  // A new tool needs its row.
  const { value: tools } = await runner.run('return Object.keys(h).filter((name) => typeof h[name] === "function");');
  assert.deepEqual([...new Set(Object.keys(SENT).map(nameOf))].sort(), tools.map((name) => `h.${name}`).sort());
});

test("a call that cannot work is refused before it reaches the host", async (t) => {
  const runner = await startRunner(t);
  const detached = /^Nested h\.bash cannot use background or foreground_wait_ms; omit both/;
  for (const [call, message] of [
    ["h.read_many([])", /^read_many expects 1\.\.64 files$/],
    ['h.read_many("a")', /^read_many expects/],
    ['h.read_many(Array(65).fill("a"))', /^read_many expects/],
    ['h.bash("ls", { background: true })', detached],
    ['h.bash("ls", { foreground_wait_ms: 0 })', detached],
    ['h.sh("ls", { background: true })', detached],
    ["h.ledger({ size: 5n })", /^tool arguments are not JSON-serializable: .*BigInt/],
    ["h.ledger({ toJSON() { throw 'no'; } })", /^tool arguments are not JSON-serializable: no$/],
  ]) {
    const { error } = await runner.fails("INVALID_ARGUMENT", `await ${call};`);
    assert.match(error.message, message, call);
  }
  assert.deepEqual(requests(runner), []);
  await runner.run('return h.read_many(Array(64).fill("a")).catch((e) => e.code);');
  assert.equal(runner.rpcCalls.length, 1);
});

test("a tool that fails throws an error with its code, its message and its detail", async (t) => {
  const runner = await startRunner(t, ({ args }) => {
    throw toolError("PERMISSION_DENIED", "write blocked", args.path === "a" ? { path: "a" } : undefined);
  });
  const { value, logs } = await runner.run(`
    const seen = [];
    for (const path of ["a", "b"]) {
      const e = await h.write(path, "x").catch((e) => e);
      seen.push([e instanceof Error, e.name, e.code, e.message, "detail" in e, e.detail]);
      if (path === "a") console.log(e);
    }
    return seen;
  `);
  assert.deepEqual(value, [
    [true, "PERMISSION_DENIED", "PERMISSION_DENIED", "write blocked", true, { path: "a" }],
    [true, "PERMISSION_DENIED", "PERMISSION_DENIED", "write blocked", false, null],
  ]);
  assert.deepEqual(logs, ["PERMISSION_DENIED: write blocked\n    at run_code.mjs:4:25"]);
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

test("h.sh gives the streams of h.bash, and what the model has to know about them", async (t) => {
  let result = { status: "failed", exit_code: 7, stdout: "out\n", stderr: "err\n" };
  const runner = await startRunner(t, () => ({ ...result, output: "out\nerr", output_ref: "blob" }));
  const short = async () => (await runner.run('return { ...(await h.sh("check")) };')).value;
  assert.deepEqual(await short(), result);

  const cut = { stdout_truncated: false, stderr_truncated: true, evidence_handle: "blob" };
  result = { ...result, ...cut, warnings: ["slow"] };
  assert.deepEqual(await short(), result);
  result = { status: "cancelled", stdout: "", stderr: "", stdout_truncated: false, evidence_handle: "blob" };
  assert.deepEqual(await short(), { status: "cancelled", exit_code: null, stdout: "", stderr: "" });
  assert.deepEqual(requests(runner), Array(3).fill(["h.bash", { cmd: "check" }]));

  const output = async (stdout, stderr) => {
    result = { status: "succeeded", exit_code: 0, stdout, stderr };
    return (await runner.run('return (await h.sh("check")).output;')).value;
  };
  assert.equal(await output("out\n", "err\n"), "out\nerr\n");
  assert.equal(await output("out", "err"), "out\nerr");
  assert.equal(await output("", "err"), "err");
  assert.equal(await output("", ""), "");
});
