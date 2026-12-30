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

const agents = {
  cc: "Claude Code 2.1.357",
  "minar-text": "Minar, text",
  "minar-pictures": "Minar, pictures",
  codex: "Codex 0.180.0, GPT-6.3 Astra",
};
const tinyledgerRuns = {
  "claude-opus-5-6": { cc: 1, "minar-text": 1, "minar-pictures": 1 },
  "gpt-6.3-astra": { codex: 2, "minar-astra": 1, "minar-astra-pictures": 1 },
  "claude-sonnet-5-6": { cc: 1, "minar-text": 1, "minar-pictures": 1 },
};
const ticketRuns = { cc: 3, "minar-text": 1, "minar-pictures": 2, codex: 3 };
const prices = {
  "claude-opus-5-6": { uncached_input_tokens: 4, cache_write_tokens: 5, cache_read_tokens: 0.2, output_tokens: 20 },
  "claude-sonnet-5-6": { uncached_input_tokens: 2, cache_write_tokens: 2.5, cache_read_tokens: 0.1, output_tokens: 10 },
  "gpt-6.3-astra": { uncached_input_tokens: 10, cache_write_tokens: 0, cache_read_tokens: 0.4, output_tokens: 40 },
};
const usageFields = [
  "suite",
  "task",
  "model",
  "variant",
  "score",
  "estimated_cost_usd",
  "model_responses",
  "context_switches",
  "agent_seconds",
  ...Object.keys(prices["claude-opus-5-6"]),
];

const modelOf = (variant) => (variant.startsWith("codex") ? "gpt-6.3-astra" : "claude-opus-5-6");
const groupOf = (row) => row.variant.replace(/-r\d$/, "");

const variantsOf = (runs) =>
  Object.entries(runs).flatMap(([g, count]) => Array.from({ length: count }, (_, i) => g + "-r" + (i + 1)));

function checkRuns(raw, variants) {
  const rows = JSON.parse(raw);
  assert.ok(Array.isArray(rows) && JSON.stringify(rows, null, 2) + "\n" === raw, "noncanonical results");
  assert.deepEqual(
    rows.map((r) => r.variant),
    variants,
  );
  return rows;
}

function checkUsage(row) {
  for (const field of usageFields.slice(6)) {
    // Codex reports no cache writes, and a run can fit into one window.
    const least = ["cache_write_tokens", "context_switches"].includes(field) ? 0 : 1;
    assert.ok(Number.isSafeInteger(row[field]) && row[field] >= least, "invalid count");
  }
  const cost = Object.entries(prices[row.model]).reduce((n, [field, price]) => n + row[field] * price, 0) / 1e6;
  assert.ok(Math.abs(cost - row.estimated_cost_usd) < 1e-6, "cost does not match tokens");
}

function validateTinyledger(raw) {
  const models = Object.entries(tinyledgerRuns).flatMap(([model, runs]) => variantsOf(runs).map(() => model));
  const rows = checkRuns(raw, Object.values(tinyledgerRuns).flatMap(variantsOf));
  for (const [i, row] of rows.entries()) {
    assert.deepEqual(Object.keys(row), usageFields, "unexpected public fields");
    assert.ok(row.suite === "tinyledger" && row.task === "tinyledger-v6s", "unexpected trial");
    assert.ok(row.score >= 0.99 && row.score <= 1, "the page says that all scores are between 0.992 and 1");
    assert.equal(row.model, models[i]);
    checkUsage(row);
  }
  return rows;
}

const sonnet56Groups = { cc: "Claude Code 2.1.357", minar: "Minar, earlier build" };
const sonnet56Wide = {
  "cc-400k": "Claude Code 2.1.357",
  "minar-earlier-400k": "Minar, earlier build",
  "minar-text-400k": "Minar, text",
  "minar-pictures-400k": "Minar, pictures",
};
const sonnet56Runs = { cc: 3, minar: 3, ...Object.fromEntries(Object.keys(sonnet56Wide).map((id) => [id, 1])) };
const kilnParts = { feature: 0.3, bugfix: 0.3, noreg: 0.15, memory: 0.25 };
const kilnScores = [
  "score",
  "score_adjusted",
  ...Object.keys(kilnParts),
  ...Object.keys(kilnParts).map((p) => p + "_adjusted"),
];
const kilnFields = [...usageFields.slice(0, 4), ...kilnScores, ...usageFields.slice(5)];

function validateKiln(raw, runs = ticketRuns, model = modelOf, fields = kilnFields) {
  const rows = checkRuns(raw, variantsOf(runs));
  for (const row of rows) {
    assert.deepEqual(Object.keys(row), fields, "unexpected public fields");
    assert.ok(row.suite === "kiln" && row.task === "kiln-77" && row.model === model(row.variant), "unexpected trial");
    assert.ok(
      kilnScores.every((f) => Number.isFinite(row[f]) && row[f] >= 0 && row[f] <= 1),
      "invalid score",
    );
    for (const suffix of ["", "_adjusted"]) {
      const total = Object.entries(kilnParts).reduce((n, [part, weight]) => n + row[part + suffix] * weight, 0);
      assert.ok(Math.abs(total - row["score" + suffix]) < 2e-4, "score does not match its parts");
    }
    checkUsage(row);
  }
  return rows;
}

function validateSonnet56() {
  const fields = [...kilnFields, "window"];
  const rows = validateKiln(read("kiln-results-sonnet56.json"), sonnet56Runs, () => "claude-sonnet-5-6", fields);
  for (const row of rows) assert.equal(row.window, groupOf(row) in sonnet56Wide ? 400000 : 256000);
  return rows;
}

const roadmapTasks = {
  "fbr-3.0.0-roadmap": "Fiber 3.0.0",
  "glz-7.0.2-roadmap": "Glaze 7.0.2",
  "mko-7.0.0-roadmap": "MikroORM 7.0.0",
  "pyg-2.7.0-roadmap": "PyTorch Geometric 2.7.0",
  "slt-1.14.0-roadmap": "Slint 1.14.0",
};

function validateRoadmap() {
  const raw = read("roadmapbench-results.json");
  const rows = JSON.parse(raw);
  assert.equal(JSON.stringify(rows, null, 2) + "\n", raw, "noncanonical results");
  assert.deepEqual(
    rows.map((r) => r.task + " " + r.variant),
    Object.keys(roadmapTasks).flatMap((task) =>
      ["cc-r1", "cc-r2", "minar-pictures-r1", "minar-pictures-r2"].map((variant) => task + " " + variant),
    ),
  );
  for (const row of rows) {
    assert.deepEqual(Object.keys(row), usageFields, "unexpected public fields");
    assert.ok(row.suite === "roadmapbench" && row.model === "claude-opus-5-6", "unexpected trial");
    assert.ok(row.score >= 0 && row.score <= 1, "invalid score");
    checkUsage(row);
  }
  return rows;
}

test("public benchmark directory has only the index and seven exact result matrices", () => {
  const files = readdirSync(dir);
  assert.ok(
    files.length === 8 &&
      files.every(
        (name) =>
          [
            "README.md",
            "short-results.json",
            "long-results.json",
            "tinyledger-results.json",
            "tickets-results.json",
            "kiln-results-sonnet56.json",
            "roadmapbench-results.json",
            "picture-reading-results.json",
          ].includes(name) && lstatSync(new URL(name, dir)).isFile(),
      ),
    "unexpected public file or link",
  );
  assert.equal(validate(read("short-results.json"), false).length, 270);
  assert.equal(validate(read("long-results.json"), true).length, 7);
  assert.equal(validateTinyledger(read("tinyledger-results.json")).length, 10);
  assert.equal(validateKiln(read("tickets-results.json")).length, 9);
  assert.equal(validateSonnet56().length, 10);
  assert.equal(validateRoadmap().length, 20);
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

/** Whether the page has a table line with exactly these cells. */
function has(cells, what) {
  const line = "| " + cells.join(" | ") + " |";
  assert.ok(read("README.md").split("\n").includes(line), what + " out of date: " + line);
}

const costLabels = {
  cache_read_tokens: "Cache read",
  output_tokens: "Output",
  uncached_input_tokens: "Uncached input",
  cache_write_tokens: "Cache write",
};
const mean = (rows, id, value) => {
  const group = rows.filter((r) => groupOf(r) === id);
  return group.reduce((n, r) => n + value(r), 0) / group.length;
};

function reconcileCosts(rows) {
  const ids = Object.keys(agents);
  for (const [field, label] of Object.entries(costLabels)) {
    const cost = (row) => (row[field] * prices[row.model][field]) / 1e6;
    has([label, ...ids.map((id) => mean(rows, id, cost).toFixed(2))], field);
  }
  has(["Total", ...ids.map((id) => mean(rows, id, (r) => r.estimated_cost_usd).toFixed(2))], "total");
}

/** The cells from the cost to the time, as the mean of the runs of one configuration. */
function usageCells(rows, id) {
  const value = (field) => mean(rows, id, (r) => r[field]);
  return [
    "**" + value("estimated_cost_usd").toFixed(2) + "**",
    Math.round(value("model_responses")),
    Math.round(value("context_switches")),
    (value("cache_write_tokens") / 1e6).toFixed(2),
    (value("cache_read_tokens") / 1e6).toFixed(2),
    (value("output_tokens") / 1e6).toFixed(3),
    Math.round(value("agent_seconds")),
  ];
}

test("the tables of the first long task reconcile against the published trials", () => {
  const rows = validateTinyledger(read("tinyledger-results.json"));
  const sonnet = rows.filter((r) => r.model === "claude-sonnet-5-6");
  const others = rows.filter((r) => r.model !== "claude-sonnet-5-6");
  for (const id of Object.keys(agents)) has([agents[id], ...usageCells(others, id)], id);
  has(["Minar, text, GPT-6.3 Astra", ...usageCells(others, "minar-astra")], "minar-astra");
  has(["Minar, pictures, GPT-6.3 Astra", ...usageCells(others, "minar-astra-pictures")], "minar-astra-pictures");
  for (const row of sonnet) {
    has([agents[groupOf(row)], row.score.toFixed(3), ...usageCells(sonnet, groupOf(row))], "Sonnet, " + row.variant);
  }
  reconcileCosts(others);
});

const kilnLabels = {
  bugfix: "Bug fixes and incidents",
  feature: "Features",
  noreg: "Old features after a change of requirements",
  memory: "Long-term rules",
};

function reconcileKiln(rows, groups) {
  const ids = Object.keys(groups);
  for (const [id, name] of Object.entries(groups)) {
    const group = rows.filter((r) => groupOf(r) === id);
    has(
      [
        name,
        ...["score", "score_adjusted"].flatMap((f) => [
          group.map((r) => r[f].toFixed(3)).join(" / "),
          "**" + mean(rows, id, (r) => r[f]).toFixed(3) + "**",
        ]),
        group.map((r) => r.estimated_cost_usd.toFixed(2)).join(" / "),
        "**" + mean(rows, id, (r) => r.estimated_cost_usd).toFixed(2) + "**",
        Math.round(mean(rows, id, (r) => r.model_responses)),
        Math.round(mean(rows, id, (r) => r.agent_seconds)),
      ],
      "summary",
    );
  }
  for (const [field, label] of Object.entries(kilnLabels)) {
    const scores = ["", "_adjusted"].flatMap((s) => ids.map((id) => mean(rows, id, (r) => r[field + s]).toFixed(3)));
    has([label, kilnParts[field].toFixed(2), ...scores], field);
  }
}

test("the tables of the second long task reconcile against the published trials", () => {
  const rows = validateKiln(read("tickets-results.json"));
  reconcileKiln(rows, agents);
  reconcileCosts(rows);
});

test("the tables of the second long task with Sonnet 5.6 reconcile against the published trials", () => {
  const rows = validateSonnet56();
  reconcileKiln(rows, sonnet56Groups);
  for (const [field, label] of Object.entries(costLabels)) {
    const [cc, minar] = ["cc", "minar"].map((id) => mean(rows, id, (r) => (r[field] * prices[r.model][field]) / 1e6));
    const delta = (minar < cc ? "−" : "+") + Math.abs(minar - cc).toFixed(2);
    has([label, cc.toFixed(2), minar.toFixed(2), delta], field);
  }
  for (const [id, name] of Object.entries(sonnet56Wide)) {
    const scores = ["score", "score_adjusted"].map((f) => mean(rows, id, (r) => r[f]).toFixed(3));
    has([name, ...scores, ...usageCells(rows, id)], id);
  }
});

test("the table of RoadmapBench reconciles against the published trials", () => {
  const rows = validateRoadmap();
  for (const [task, name] of Object.entries(roadmapTasks)) {
    for (const id of ["cc", "minar-pictures"]) {
      const group = rows.filter((r) => r.task === task && groupOf(r) === id);
      has(
        [
          name,
          agents[id],
          group.map((r) => r.score.toFixed(3)).join(" / "),
          group.map((r) => r.estimated_cost_usd.toFixed(2)).join(" / "),
          "**" + mean(group, id, (r) => r.estimated_cost_usd).toFixed(2) + "**",
          Math.round(mean(group, id, (r) => r.model_responses)),
          Math.round(mean(group, id, (r) => r.agent_seconds)),
        ],
        task,
      );
    }
  }
});

test("the tables of the drawings reconcile against the lines that were read", () => {
  const raw = read("picture-reading-results.json");
  const calls = JSON.parse(raw);
  assert.equal(JSON.stringify(calls, null, 2) + "\n", raw, "noncanonical results");
  const folder = new URL("picture-reading/", import.meta.url);
  const lines = (text) => readFileSync(new URL(text + ".txt", folder), "utf8").split(/\r?\n/);
  const drawings = Map.groupBy(calls, (c) => JSON.stringify([c.cell, c.typeface, c.dashes_marked]));
  assert.equal(drawings.size, 14);
  for (const [key, group] of drawings) {
    assert.equal(new Set(group.map((c) => c.text + c.round)).size, group.length, "duplicate call");
    for (const call of group) {
      assert.equal(call.right + call.wrong.length, call.lines);
      for (const { line, read } of call.wrong) {
        assert.notEqual(
          lines(call.text)
            [line - 1].replace(/^\d+\|/, "")
            .trimEnd(),
          read,
          "this line is right",
        );
      }
    }
    const score = (of) => {
      const some = group.filter((c) => c.text.startsWith(of));
      const sum = (field) => some.reduce((n, c) => n + c[field], 0);
      return some.length ? sum("right") + "/" + sum("lines") : "—";
    };
    const tokens = new Map(group.map((c) => [c.text, c.picture_tokens]));
    const total = tokens.size === 5 ? [...tokens.values()].reduce((a, b) => a + b).toLocaleString("en-US") : "—";
    const [cell, typeface] = JSON.parse(key);
    has(
      [
        cell.replace("x", "×"),
        typeface,
        total,
        score("code"),
        score("commits"),
        score("chinese"),
        "**" + score("") + "**",
      ],
      "drawing",
    );
  }
});
