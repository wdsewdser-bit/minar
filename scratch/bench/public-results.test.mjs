// Only publish reviewed task IDs and outcomes. Never include a rejected value in CI logs.
import assert from "node:assert/strict";
import { lstatSync, readFileSync, readdirSync } from "node:fs";
import test from "node:test";

const dir = new URL("../../docs/benchmarks/", import.meta.url);
const read = name => readFileSync(new URL(name, dir), "utf8").replaceAll("\r\n", "\n");
const terminal = "terminal-bench-2.0";
const swe = "swe-bench-verified";
const shortTasks = {
  [terminal]: [
    "build-cython-ext", "headless-terminal", "hf-model-inference", "log-summary-date-ranges",
    "merge-diff-arc-agi-task", "nginx-request-logging", "query-optimize", "sparql-university",
    "torch-pipeline-parallelism", "winning-avg-corewars",
  ],
  [swe]: [
    "astropy__astropy-14369", "astropy__astropy-7671", "django__django-13344", "django__django-14170",
    "django__django-15280", "django__django-15368", "django__django-15499", "django__django-16485",
    "django__django-16662", "django__django-16877", "django__django-9296", "matplotlib__matplotlib-20826",
    "matplotlib__matplotlib-25332", "pydata__xarray-7393", "pylint-dev__pylint-8898",
    "scikit-learn__scikit-learn-13328", "sphinx-doc__sphinx-7590", "sympy__sympy-16886",
    "sympy__sympy-17630", "sympy__sympy-21847",
  ],
};
const shortVariants = [
  "cc-no-subagents", "minar-no-subagents", "cc-subagents-enabled", "minar-subagents-enabled",
  "freehand", "pi", "minar-main-regression", "minar-verify-receipt", "minar-edit-local",
];
const longVariants = [
  "minar-baseline-r1", "minar-batch-r2", "minar-main-r1", "minar-workstyle-r1", "cc-r1", "cc-r2", "pi-r1",
];
const fields = ["suite", "task", "variant", "score", "estimated_cost_usd", "result"];
const allowed = (suite, task, variant) => JSON.stringify([suite, task, variant]);

function validate(raw, long) {
  let rows;
  try { rows = JSON.parse(raw); } catch { throw new Error("malformed public results"); }
  // Canonical JSON also prevents extra data concealed in duplicate object fields.
  assert.ok(Array.isArray(rows) && JSON.stringify(rows, null, 2) + "\n" === raw, "noncanonical results");
  const remaining = new Set();
  const tasks = long ? { tinyledger: ["tinyledger-v6s"] } : shortTasks;
  for (const [suite, names] of Object.entries(tasks)) {
    for (const task of names) for (const variant of long ? longVariants : shortVariants) {
      remaining.add(allowed(suite, task, variant));
    }
  }
  for (const row of rows) {
    assert.ok(row && typeof row === "object" && Object.keys(row).length === fields.length &&
      fields.every(field => Object.hasOwn(row, field)), "unexpected public fields");
    const {suite, task, variant, score, estimated_cost_usd: cost, result} = row;
    assert.ok(remaining.delete(allowed(suite, task, variant)), "unknown or duplicate trial");
    if (!long && variant === "minar-edit-local" && ["pydata__xarray-7393", "pylint-dev__pylint-8898"].includes(task)) {
      assert.ok(result === "incomplete" && score === null && cost === null, "missing trial must remain unscored");
      continue;
    }
    assert.ok(Number.isFinite(cost) && cost >= 0, "invalid cost");
    assert.ok(long ? result === "scored" && Number.isFinite(score) && score >= 0 && score <= 1 :
      (result === "passed" && score === 1) || (result === "failed" && score === 0), "inconsistent result");
  }
  assert.ok(remaining.size === 0, "missing trials");
  return rows;
}

test("public benchmark directory has only the index and two exact result matrices", () => {
  const files = readdirSync(dir);
  assert.ok(files.length === 3 && files.every(name => ["README.md", "short-results.json", "long-results.json"].includes(name)
    && lstatSync(new URL(name, dir)).isFile()), "unexpected public file or link");
  assert.equal(validate(read("short-results.json"), false).length, 270);
  assert.equal(validate(read("long-results.json"), true).length, 7);
});

test("reject extra fields, paths, hidden duplicate keys, invalid scores and accidental duplicate trials", () => {
  const raw = read("short-results.json");
  const rows = validate(raw, false);
  const row = rows[0];
  for (const patch of [
    { notes: "" }, { variant: "../private" }, { task: "X:\\private" }, { result: ["passed"] },
    { score: 0.5 }, { estimated_cost_usd: "/private" }, rows[1],
  ]) {
    assert.throws(() => validate(JSON.stringify([{...row, ...patch}, ...rows.slice(1)], null, 2) + "\n", false));
  }
  assert.throws(() => validate(raw.replace('"task":', '"task":"extra","task":'), false));
});

test("the published tables reconcile against scored trials without imputing missing values", () => {
  const index = read("README.md").split("\n").filter(line => line.startsWith("| `"));
  const short = validate(read("short-results.json"), false);
  const long = validate(read("long-results.json"), true);
  const table = (id, cells) => "| `" + id + "` | " + cells.join(" | ") + " |";
  const rate = rows => rows.filter(r => r.result === "passed").length + "/" + rows.length;
  const expected = shortVariants.map(id => {
    const group = short.filter(r => r.variant === id);
    const scored = group.filter(r => r.result !== "incomplete");
    return table(id, [rate(scored.filter(r => r.suite === terminal)), rate(scored.filter(r => r.suite === swe)),
      rate(scored), group.length - scored.length, scored.reduce((n, row) => n + row.estimated_cost_usd, 0).toFixed(4)]);
  });
  for (const id of longVariants) {
    const row = long.find(r => r.variant === id);
    expected.push(table(id, [row.score, row.estimated_cost_usd.toFixed(4)]));
  }
  assert.ok(index.length === expected.length && expected.every(row => index.includes(row)), "summary tables out of date");
});
