// Only publish reviewed task IDs and outcomes. Never include a rejected value in CI logs.
import assert from "node:assert/strict";
import { lstatSync, readdirSync, readFileSync } from "node:fs";
import test from "node:test";

const dir = new URL("../../docs/benchmarks/", import.meta.url);
const read = (name) => readFileSync(new URL(name, dir), "utf8").replaceAll("\r\n", "\n");
const terminal = "terminal-bench-2.0";
const swe = "swe-bench-verified";
const shortTasks = {
  [terminal]: [
    "build-cython-ext",
    "headless-terminal",
    "hf-model-inference",
    "log-summary-date-ranges",
    "merge-diff-arc-agi-task",
    "nginx-request-logging",
    "query-optimize",
    "sparql-university",
    "torch-pipeline-parallelism",
    "winning-avg-corewars",
  ],
  [swe]: [
    "astropy__astropy-14369",
    "astropy__astropy-7671",
    "django__django-13344",
    "django__django-14170",
    "django__django-15280",
    "django__django-15368",
    "django__django-15499",
    "django__django-16485",
    "django__django-16662",
    "django__django-16877",
    "django__django-9296",
    "matplotlib__matplotlib-20826",
    "matplotlib__matplotlib-25332",
    "pydata__xarray-7393",
    "pylint-dev__pylint-8898",
    "scikit-learn__scikit-learn-13328",
    "sphinx-doc__sphinx-7590",
    "sympy__sympy-16886",
    "sympy__sympy-17630",
    "sympy__sympy-21847",
  ],
};
const shortVariants = [
  "cc-no-subagents",
  "minar-no-subagents",
  "cc-subagents-enabled",
  "minar-subagents-enabled",
  "freehand",
  "pi",
  "minar-main-regression",
  "minar-verify-receipt",
  "minar-edit-local",
];
const longVariants = [
  "minar-baseline-r1",
  "minar-batch-r2",
  "minar-main-r1",
  "minar-workstyle-r1",
  "cc-r1",
  "cc-r2",
  "pi-r1",
];
const fields = [
  "suite",
  "task",
  "variant",
  "score",
  "estimated_cost_usd",
  "result",
  "model_responses",
  "response_count_basis",
];
const tokenFields = ["output_tokens_k", "cache_read_tokens_k", "cache_write_tokens_k"];
const longFields = [
  ...fields,
  ...tokenFields,
  "evidence_read_responses",
  "verified_evidence_packets",
  "estimated_cost_basis",
];
const shortBasis = [
  "cc_assistant_response",
  "minar_sdk_response",
  "cc_assistant_response",
  "minar_sdk_response",
  "provider_completed_usage",
  "pi_client_assistant_turn",
  "minar_sdk_response",
  null,
  null,
];
const longBasis = [
  "minar_sdk_response",
  "minar_sdk_response",
  "minar_sdk_response",
  "minar_sdk_response",
  "unique_upstream_request",
  "unique_upstream_request",
  "unique_sdk_assistant_id",
];
const countOk = (n) => Number.isSafeInteger(n) && n > 0;
const edge = (row) => [row.model_responses, row.response_count_basis];
const allowed = (suite, task, variant) => JSON.stringify([suite, task, variant]);

function validate(raw, long) {
  let rows;
  try {
    rows = JSON.parse(raw);
  } catch {
    throw new Error("malformed public results");
  }
  // Canonical JSON also prevents extra data concealed in duplicate object fields.
  assert.ok(Array.isArray(rows) && JSON.stringify(rows, null, 2) + "\n" === raw, "noncanonical results");
  const remaining = new Set();
  const tasks = long ? { tinyledger: ["tinyledger-v6s"] } : shortTasks;
  for (const [suite, names] of Object.entries(tasks)) {
    for (const task of names)
      for (const variant of long ? longVariants : shortVariants) {
        remaining.add(allowed(suite, task, variant));
      }
  }
  const expectedFields = long ? longFields : fields;
  for (const row of rows) {
    assert.ok(
      row &&
        typeof row === "object" &&
        Object.keys(row).length === expectedFields.length &&
        expectedFields.every((field) => Object.hasOwn(row, field)),
      "unexpected public fields",
    );
    const { suite, task, variant, score, estimated_cost_usd: cost, result } = row;
    assert.ok(remaining.delete(allowed(suite, task, variant)), "unknown or duplicate trial");
    const [n, basis] = edge(row);
    const expectedBasis = long ? longBasis[longVariants.indexOf(variant)] : shortBasis[shortVariants.indexOf(variant)];
    assert.ok(basis === expectedBasis && (basis === null ? n === null : countOk(n)), "invalid response count or basis");
    if (long) {
      assert.ok(
        tokenFields.every((field) => row[field] === null || (Number.isFinite(row[field]) && row[field] >= 0)),
        "invalid token total",
      );
      assert.ok(
        countOk(row.evidence_read_responses) &&
          row.evidence_read_responses <= n &&
          row.verified_evidence_packets === 384,
        "invalid evidence coverage",
      );
      const costBasis =
        variant === "pi-r1"
          ? "gateway_usage"
          : ["cc-r2", "minar-workstyle-r1"].includes(variant)
            ? "visible_responses"
            : "reported_usage";
      assert.ok(row.estimated_cost_basis === costBasis, "unexpected cost coverage");
    }
    if (!long && variant === "minar-edit-local" && ["pydata__xarray-7393", "pylint-dev__pylint-8898"].includes(task)) {
      assert.ok(result === "incomplete" && score === null && cost === null, "missing trial must remain unscored");
      continue;
    }
    assert.ok(Number.isFinite(cost) && cost >= 0, "invalid cost");
    assert.ok(
      long
        ? result === "scored" && Number.isFinite(score) && score >= 0 && score <= 1
        : (result === "passed" && score === 1) || (result === "failed" && score === 0),
      "inconsistent result",
    );
  }
  assert.ok(remaining.size === 0, "missing trials");
  return rows;
}

const opus56Groups = {
  cc: "Claude Code 2.1.357",
  "minar-base": "Minar before the changes",
  "minar-text-output": "Minar with plain tool results only",
  "minar-all-three": "Minar with all three changes",
};
const opus56Prices = { uncached_input_tokens: 4, cache_write_tokens: 5, cache_read_tokens: 0.2, output_tokens: 20 };
const opus56Fields = [
  "suite",
  "task",
  "model",
  "variant",
  "score",
  "estimated_cost_usd",
  "model_responses",
  "context_switches",
  "agent_seconds",
  ...Object.keys(opus56Prices),
];

function validateOpus56(raw) {
  const rows = JSON.parse(raw);
  assert.ok(Array.isArray(rows) && JSON.stringify(rows, null, 2) + "\n" === raw, "noncanonical results");
  assert.deepEqual(
    rows.map((r) => r.variant),
    Object.keys(opus56Groups).flatMap((g) => [1, 2, 3].map((n) => g + "-r" + n)),
  );
  for (const row of rows) {
    assert.deepEqual(Object.keys(row), opus56Fields, "unexpected public fields");
    assert.ok(
      row.suite === "tinyledger" && row.task === "tinyledger-v6s" && row.model === "claude-opus-5-6" && row.score === 1,
      "unexpected trial",
    );
    assert.ok(
      opus56Fields.slice(6).every((field) => countOk(row[field])),
      "invalid count",
    );
    const cost = Object.entries(opus56Prices).reduce((n, [field, price]) => n + row[field] * price, 0) / 1e6;
    assert.ok(Math.abs(cost - row.estimated_cost_usd) < 1e-6, "cost does not match tokens");
  }
  return rows;
}

const kilnGroups = { cc: "Claude Code 2.1.357", minar: "Minar, earlier build", "minar-new": "Minar, later build" };
const sonnet56Groups = { cc: "Claude Code 2.1.357", minar: "Minar, later build" };
const sonnet56Prices = { uncached_input_tokens: 2, cache_write_tokens: 2.5, cache_read_tokens: 0.1, output_tokens: 10 };
const kilnParts = { feature: 0.3, bugfix: 0.3, noreg: 0.15, memory: 0.25 };
const kilnScores = [
  "score",
  "score_adjusted",
  ...Object.keys(kilnParts),
  ...Object.keys(kilnParts).map((p) => p + "_adjusted"),
];
const kilnFields = [...opus56Fields.slice(0, 4), ...kilnScores, ...opus56Fields.slice(5)];

function validateKiln(raw, model = "claude-opus-5-6", groups = kilnGroups, prices = opus56Prices) {
  const rows = JSON.parse(raw);
  assert.ok(Array.isArray(rows) && JSON.stringify(rows, null, 2) + "\n" === raw, "noncanonical results");
  assert.deepEqual(
    rows.map((r) => r.variant),
    Object.keys(groups).flatMap((g) => [1, 2, 3].map((n) => g + "-r" + n)),
  );
  for (const row of rows) {
    assert.deepEqual(Object.keys(row), kilnFields, "unexpected public fields");
    assert.ok(row.suite === "kiln" && row.task === "kiln-77" && row.model === model, "unexpected trial");
    assert.ok(
      kilnScores.every((f) => Number.isFinite(row[f]) && row[f] >= 0 && row[f] <= 1),
      "invalid score",
    );
    for (const suffix of ["", "_adjusted"]) {
      const total = Object.entries(kilnParts).reduce((n, [part, weight]) => n + row[part + suffix] * weight, 0);
      assert.ok(Math.abs(total - row["score" + suffix]) < 2e-4, "score does not match its parts");
    }
    assert.ok(
      opus56Fields.slice(6).every((field) => countOk(row[field])),
      "invalid count",
    );
    const cost = Object.entries(prices).reduce((n, [field, price]) => n + row[field] * price, 0) / 1e6;
    assert.ok(Math.abs(cost - row.estimated_cost_usd) < 1e-6, "cost does not match tokens");
  }
  return rows;
}

const validateSonnet56 = () =>
  validateKiln(read("kiln-results-sonnet56.json"), "claude-sonnet-5-6", sonnet56Groups, sonnet56Prices);

test("public benchmark directory has only the index and five exact result matrices", () => {
  const files = readdirSync(dir);
  assert.ok(
    files.length === 6 &&
      files.every(
        (name) =>
          [
            "README.md",
            "short-results.json",
            "long-results.json",
            "long-results-opus56.json",
            "kiln-results-opus56.json",
            "kiln-results-sonnet56.json",
          ].includes(name) && lstatSync(new URL(name, dir)).isFile(),
      ),
    "unexpected public file or link",
  );
  assert.equal(validate(read("short-results.json"), false).length, 270);
  assert.equal(validate(read("long-results.json"), true).length, 7);
  assert.equal(validateOpus56(read("long-results-opus56.json")).length, 12);
  assert.equal(validateKiln(read("kiln-results-opus56.json")).length, 9);
  assert.equal(validateSonnet56().length, 6);
});

test("reject extra fields, paths, hidden duplicate keys, invalid scores and accidental duplicate trials", () => {
  const raw = read("short-results.json");
  const rows = validate(raw, false);
  const row = rows[0];
  for (const patch of [
    { notes: "" },
    { model_responses: "raw" },
    { model_responses: 0 },
    { response_count_basis: "../private" },
    { variant: "../private" },
    { task: "X:\\private" },
    { result: ["passed"] },
    { score: 0.5 },
    { estimated_cost_usd: "/private" },
    rows[1],
  ]) {
    assert.throws(() => validate(JSON.stringify([{ ...row, ...patch }, ...rows.slice(1)], null, 2) + "\n", false));
  }
  assert.throws(() => validate(raw.replace('"task":', '"task":"extra","task":'), false));
});

test("the published tables reconcile against scored trials without imputing missing values", () => {
  const index = read("README.md")
    .split("\n")
    .filter((line) => line.startsWith("| `"));
  const short = validate(read("short-results.json"), false);
  const long = validate(read("long-results.json"), true);
  const table = (id, cells) => "| `" + id + "` | " + cells.join(" | ") + " |";
  const rate = (rows) => rows.filter((r) => r.result === "passed").length + "/" + rows.length;
  const expected = shortVariants.map((id) => {
    const group = short.filter((r) => r.variant === id);
    const scored = group.filter((r) => r.result !== "incomplete");
    return table(id, [
      rate(scored.filter((r) => r.suite === terminal)),
      rate(scored.filter((r) => r.suite === swe)),
      rate(scored),
      group.length - scored.length,
      scored.reduce((n, row) => n + row.estimated_cost_usd, 0).toFixed(4),
      group.every((row) => row.model_responses !== null) ? group.reduce((n, row) => n + row.model_responses, 0) : "—",
    ]);
  });
  for (const id of longVariants) {
    const row = long.find((r) => r.variant === id);
    const fmtTokens = (v) => (v === null ? "—" : v.toFixed(1));
    expected.push(
      table(id, [
        row.score,
        row.estimated_cost_usd.toFixed(4),
        row.model_responses,
        ...tokenFields.map((field) => fmtTokens(row[field])),
        row.evidence_read_responses,
      ]),
    );
  }
  assert.ok(
    index.length === expected.length && expected.every((row) => index.includes(row)),
    "summary tables out of date",
  );
});

test("published call totals match the independently reconciled cohorts", () => {
  const short = validate(read("short-results.json"), false);
  const long = validate(read("long-results.json"), true);
  const observedTotals = shortVariants.map((variant) => {
    const rows = short.filter((r) => r.variant === variant);
    return rows.every((r) => r.model_responses !== null) ? rows.reduce((n, r) => n + r.model_responses, 0) : null;
  });
  assert.deepEqual(observedTotals, [320, 250, 311, 282, 242, 332, 271, null, null]);
  assert.deepEqual(
    longVariants.map((v) => long.find((r) => r.variant === v).model_responses),
    [550, 384, 378, 267, 386, 297, 644],
  );
});

test("the Opus 5.6 tables reconcile against the published trials", () => {
  const lines = read("README.md").split("\n");
  const rows = validateOpus56(read("long-results-opus56.json"));
  const group = (id) => rows.filter((r) => r.variant.replace(/-r\d$/, "") === id);
  const mean = (id, field) => group(id).reduce((n, r) => n + r[field], 0) / 3;
  const million = (id, field, digits = 2) => (mean(id, field) / 1e6).toFixed(digits);
  for (const [id, name] of Object.entries(opus56Groups)) {
    const cells = [
      name,
      group(id)
        .map((r) => r.estimated_cost_usd.toFixed(2))
        .join(" / "),
      "**" + mean(id, "estimated_cost_usd").toFixed(2) + "**",
      Math.round(mean(id, "model_responses")),
      million(id, "cache_write_tokens"),
      million(id, "cache_read_tokens"),
      million(id, "output_tokens", 3),
      Math.round(mean(id, "agent_seconds")),
    ];
    assert.ok(lines.includes("| " + cells.join(" | ") + " |"), "summary out of date: " + id);
  }
  const labels = {
    cache_read_tokens: "Cache read",
    output_tokens: "Output",
    uncached_input_tokens: "Uncached input",
    cache_write_tokens: "Cache write",
  };
  for (const [field, label] of Object.entries(labels)) {
    const [cc, minar] = ["cc", "minar-all-three"].map((id) => (mean(id, field) * opus56Prices[field]) / 1e6);
    const delta = (minar < cc ? "−" : "+") + Math.abs(minar - cc).toFixed(2);
    assert.ok(
      lines.includes("| " + [label, cc.toFixed(2), minar.toFixed(2), delta].join(" | ") + " |"),
      "breakdown out of date: " + field,
    );
  }
});

function reconcileKiln(rows, groups, prices) {
  const lines = read("README.md").split("\n");
  const group = (id) => rows.filter((r) => r.variant.replace(/-r\d$/, "") === id);
  const mean = (id, field) => group(id).reduce((n, r) => n + r[field], 0) / 3;
  const ids = Object.keys(groups);
  const has = (cells, what) => assert.ok(lines.includes("| " + cells.join(" | ") + " |"), what + " out of date");
  for (const [id, name] of Object.entries(groups)) {
    has(
      [
        name,
        ...["score", "score_adjusted"].flatMap((f) => [
          group(id)
            .map((r) => r[f].toFixed(3))
            .join(" / "),
          "**" + mean(id, f).toFixed(3) + "**",
        ]),
        group(id)
          .map((r) => r.estimated_cost_usd.toFixed(2))
          .join(" / "),
        "**" + mean(id, "estimated_cost_usd").toFixed(2) + "**",
        Math.round(mean(id, "model_responses")),
        Math.round(mean(id, "agent_seconds")),
      ],
      "summary",
    );
  }
  const parts = {
    bugfix: "Bug fixes and incidents",
    feature: "Features",
    noreg: "Old features after a change of requirements",
    memory: "Long-term rules",
  };
  for (const [field, label] of Object.entries(parts)) {
    has(
      [
        label,
        kilnParts[field].toFixed(2),
        ...["", "_adjusted"].flatMap((s) => ids.map((id) => mean(id, field + s).toFixed(3))),
      ],
      field,
    );
  }
  const labels = {
    cache_read_tokens: "Cache read",
    output_tokens: "Output",
    uncached_input_tokens: "Uncached input",
    cache_write_tokens: "Cache write",
  };
  for (const [field, label] of Object.entries(labels)) {
    const costs = ids.map((id) => (mean(id, field) * prices[field]) / 1e6);
    const delta = costs.at(-1) - costs[0];
    has([label, ...costs.map((c) => c.toFixed(2)), (delta < 0 ? "−" : "+") + Math.abs(delta).toFixed(2)], field);
  }
}

test("the second long-task tables reconcile against the published trials", () => {
  reconcileKiln(validateKiln(read("kiln-results-opus56.json")), kilnGroups, opus56Prices);
  reconcileKiln(validateSonnet56(), sonnet56Groups, sonnet56Prices);
});
