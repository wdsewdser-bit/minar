// Offline single-session Minar benchmark fingerprints. No Harbor/provider calls.

import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { parseArgs } from "node:util";
import { isMain } from "../../bridge/is-main.mjs";
import { analyzeSamples, distribution } from "./eval-analysis.mjs";

const VERSION = 1;
const PRICE_FIELDS = ["input_uncached", "cache_read", "cache_write_5m", "cache_write_1h", "output_total"];
const CONTROLS = [
  "task_id",
  "image_digest",
  "backend",
  "provider",
  "model",
  "effort",
  "context_window",
  "cache_ttl_secs",
  "cache_start",
  "auth",
  "stage_commit",
  "features",
  "usd_per_million",
];
const tagRE = /^[A-Za-z0-9][A-Za-z0-9_./-]{0,127}$/;
const shaRE = /^[a-f0-9]{64}$/;
// HarnessFeatures omits these fields when false; do not confuse absence in
// its serialized snapshot with an unobserved setting for these known fields.
const FALSE_BY_OMISSION = [
  "targeted_verify",
  "trace_bundling",
  "proof_carrying_patch",
  "receipt_facts",
  "agy_gateway",
  "compact_edit_ack",
  "object_object_hint",
  "numbered_experience",
  "text_pictures",
  "program_pictures",
];
const isRecord = (v) => v != null && typeof v === "object" && !Array.isArray(v);
const number = (v) => typeof v === "number" && Number.isFinite(v) && v >= 0;
const integer = (v) => Number.isSafeInteger(v) && v >= 0;
const makeHash = () => createHash("sha256");

function canonical(value) {
  if (Array.isArray(value)) return "[" + value.map(canonical).join(",") + "]";
  if (isRecord(value))
    return (
      "{" +
      Object.keys(value)
        .sort()
        .map((key) => JSON.stringify(key) + ":" + canonical(value[key]))
        .join(",") +
      "}"
    );
  return JSON.stringify(value);
}
const equal = (a, b) => canonical(a) === canonical(b);
const digest = (data) => makeHash().update(canonical(data)).digest("hex");

function validTag(value) {
  return typeof value === "string" && tagRE.test(value) && !/^(sk[-_]|gh[pousr]_|github_pat_)/i.test(value);
}

function featureSnapshot(raw) {
  if (!isRecord(raw)) throw new Error("features must be an object");
  // Session features are public flag names, primitive values and names of models, never full
  // session settings, credentials, prompt contents or arbitrary metadata.
  if (
    !Object.entries(raw).every(
      ([k, v]) =>
        /^[a-z][a-z0-9_]{0,63}$/.test(k) &&
        (typeof v === "boolean" || integer(v) || validTag(v) || v === null || (Array.isArray(v) && v.every(validTag))),
    )
  ) {
    throw new Error("unsupported feature metadata");
  }
  return raw;
}

function controls(raw) {
  if (!isRecord(raw) || !equal(Object.keys(raw).sort(), [...CONTROLS].sort())) {
    throw new Error("invalid spec fields: use exactly the named controls in the example");
  }
  for (const key of ["task_id", "backend", "provider", "model", "effort"]) {
    if (!validTag(raw[key])) throw new Error("invalid " + key);
  }
  if (typeof raw.image_digest !== "string" || !/^sha256:[a-f0-9]{64}$/.test(raw.image_digest))
    throw new Error("invalid image_digest");
  if (typeof raw.stage_commit !== "string" || !/^[a-f0-9]{40}$/.test(raw.stage_commit))
    throw new Error("invalid stage_commit");
  if (
    !["off", "low", "medium", "high", "xhigh", "max", "persistent"].includes(raw.effort) ||
    !["cold", "warm"].includes(raw.cache_start) ||
    !["oauth", "apikey", "none"].includes(raw.auth)
  ) {
    throw new Error("invalid effort, cache_start or auth");
  }
  if (!integer(raw.context_window) || raw.context_window < 1 || !integer(raw.cache_ttl_secs))
    throw new Error("invalid context_window or cache_ttl_secs");
  if (
    !isRecord(raw.usd_per_million) ||
    !equal(Object.keys(raw.usd_per_million).sort(), [...PRICE_FIELDS].sort()) ||
    !PRICE_FIELDS.every((key) => number(raw.usd_per_million[key]))
  )
    throw new Error("invalid USD rate table");
  featureSnapshot(raw.features);
  return raw;
}

function fileDigest(file) {
  if (!fs.lstatSync(file).isFile()) throw new Error("fingerprint requires ordinary files, not links or special files");
  const fd = fs.openSync(file, "r");
  try {
    const hash = makeHash();
    const buf = Buffer.allocUnsafe(128 * 1024);
    for (let n; (n = fs.readSync(fd, buf, 0, buf.length)) > 0; ) hash.update(buf.subarray(0, n));
    return hash.digest("hex");
  } finally {
    fs.closeSync(fd);
  }
}

function treeDigest(root, names) {
  const rows = [];
  function visit(rel) {
    const file = path.join(root, ...rel.split("/"));
    if (fs.lstatSync(file).isDirectory()) {
      const names = fs.readdirSync(file).sort();
      rows.push([rel, "dir"]);
      for (const name of names) visit(rel + "/" + name);
    } else {
      rows.push([rel, fileDigest(file)]);
    }
  }
  for (const name of names) visit(name);
  return digest(rows);
}

export function plan({ spec, task, binary }) {
  const declared = controls(spec);
  if (
    !fs.lstatSync(task).isDirectory() ||
    !fs.lstatSync(path.join(task, "environment")).isDirectory() ||
    !fs.lstatSync(path.join(task, "tests")).isDirectory()
  )
    throw new Error("expected a Harbor task folder with environment/ and tests/");
  const inputs = {
    task_digest: treeDigest(task, ["task.toml", "instruction.md", "environment"]),
    grader_digest: treeDigest(task, ["tests"]),
    staged_binary_sha256: fileDigest(binary),
    controls: declared,
  };
  return { version: VERSION, kind: "plan", fingerprint: digest(inputs), ...inputs };
}

function inputsOf(manifest, kind) {
  if (!isRecord(manifest) || manifest.version !== VERSION || manifest.kind !== kind) {
    throw new Error("expected a v1 " + kind + " manifest");
  }
  const { task_digest, grader_digest, staged_binary_sha256 } = manifest;
  if (![task_digest, grader_digest, staged_binary_sha256].every((v) => typeof v === "string" && shaRE.test(v))) {
    throw new Error("invalid input hashes");
  }
  const inputs = { task_digest, grader_digest, staged_binary_sha256, controls: controls(manifest.controls) };
  if (digest(inputs) !== manifest.fingerprint) throw new Error("input fingerprint mismatch");
  return inputs;
}

function tokenTotals(rows, rates) {
  const metrics = {
    usage_rows: rows.length,
    unknown_or_partial_rows: 0,
    unknown_cache_split_rows: 0,
    tokens_known: Object.fromEntries(PRICE_FIELDS.map((field) => [field, null])),
    normalized_usd_by_component: null,
  };
  for (const r of rows) {
    // Only a known zero total makes absent TTL fields safely zero.
    if (r.cache_write_total === 0) {
      r.cache_write_5m ??= 0;
      r.cache_write_1h ??= 0;
    }
    if (integer(r.cache_write_total) && r.cache_write_5m === r.cache_write_total) r.cache_write_1h ??= 0;
    if (integer(r.cache_write_total) && r.cache_write_1h === r.cache_write_total) r.cache_write_5m ??= 0;
    if (
      r.source !== "reported" ||
      r.partial ||
      !["input_uncached", "cache_read", "output_total"].every((k) => integer(r[k]))
    ) {
      metrics.unknown_or_partial_rows++;
    }
    if (
      !integer(r.cache_write_total) ||
      !integer(r.cache_write_5m) ||
      !integer(r.cache_write_1h) ||
      r.cache_write_total !== r.cache_write_5m + r.cache_write_1h
    )
      metrics.unknown_cache_split_rows++;
    if (r.source === "reported" && !r.partial) {
      for (const field of PRICE_FIELDS)
        if (integer(r[field])) metrics.tokens_known[field] = (metrics.tokens_known[field] ?? 0) + r[field];
    }
  }
  if (rows.length > 0 && !metrics.unknown_or_partial_rows && !metrics.unknown_cache_split_rows) {
    metrics.normalized_usd_by_component = Object.fromEntries(
      PRICE_FIELDS.map((k) => [k, (metrics.tokens_known[k] * rates[k]) / 1_000_000]),
    );
  }
  return metrics;
}

export async function observe({ planned, spec, task, binary, dbFile, session, launch }) {
  const recorded = launch ? (await import("./eval-launch.mjs")).readLaunch(launch) : null;
  const plannedInputs = inputsOf(planned, "plan");
  const observedInputs = inputsOf(plan({ spec, task, binary }), "plan");
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(dbFile, { readOnly: true });
  try {
    db.exec("PRAGMA query_only=ON; BEGIN");
    const row = db.prepare("SELECT parent_session_id,features_json FROM session WHERE id=?").get(session);
    if (!row) throw new Error("session not found");
    const features = featureSnapshot(JSON.parse(row.features_json));
    for (const flag of FALSE_BY_OMISSION) if (!Object.hasOwn(features, flag)) features[flag] = false;
    const runs = db
      .prepare("SELECT state,started_at_ms,ended_at_ms FROM run WHERE session_id=? ORDER BY started_at_ms,id")
      .all(session);
    const mainRuns = db
      .prepare(
        "SELECT state,started_at_ms,ended_at_ms FROM run r WHERE session_id=? AND EXISTS (SELECT 1 FROM usage u WHERE u.run_id=r.id AND u.purpose='main') ORDER BY started_at_ms,id",
      )
      .all(session);
    const start = mainRuns[0]?.started_at_ms;
    const end =
      mainRuns.length && mainRuns.every((r) => integer(r.ended_at_ms))
        ? mainRuns.reduce((a, r) => Math.max(a, r.ended_at_ms), 0)
        : null;
    const marks = db
      .prepare(`SELECT at_ms,CASE type WHEN 'context.activated' THEN 'window'
        WHEN 'context.handoff_advised' THEN 'advice' WHEN 'context.handoff_rejected' THEN 'cooldown'
        WHEN 'diagnostic.hint' THEN 'hint' END AS kind
      FROM event WHERE stream_id=? AND (
        (type='context.activated' AND json_extract(payload_json,'$.reason')='skeletal_handoff') OR
        type IN ('context.handoff_advised','diagnostic.hint') OR
        (type='context.handoff_rejected' AND json_extract(payload_json,'$.reason')='cooldown'))
      ORDER BY seq`)
      .all(session);
    const children = db.prepare("SELECT count(*) AS n FROM session WHERE parent_session_id=?").get(session).n;
    const usage = db
      .prepare(`SELECT u.run_id,json_extract(u.native_json,'$.response_samples') AS samples,u.source,u.purpose,u.provider_id,u.model_id,r.backend_id,r.thinking_level,
        u.input_uncached,u.cache_read,u.cache_write_5m,u.cache_write_1h,u.cache_write_total,u.output_total,
        json_extract(u.native_json,'$.partial') AS partial
      FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=? ORDER BY r.started_at_ms,u.finalized_at_ms,u.id`)
      .all(session);
    const retries = db
      .prepare(`SELECT count(*) AS n FROM event WHERE stream_id=? AND (
      (type='provider.warning' AND (upper(json_extract(payload_json,'$.code')) LIKE '%RETRY%'
        OR json_extract(payload_json,'$.code') IN ('PROVIDER_FALLBACK','SLUMP_GUARD_QUEUED')))
      OR (type='decision.completed' AND (json_extract(payload_json,'$.fallback')=1
        OR json_extract(payload_json,'$.rotated')=1)))`)
      .get(session).n;
    const { backend, provider, model, effort } = spec;
    const routeMatches = (r) =>
      r.backend_id === backend && r.provider_id === provider && r.model_id === model && r.thinking_level === effort;
    const issues = [];
    if (!equal(plannedInputs, observedInputs)) issues.push("plan_inputs_drift");
    if (row.parent_session_id || children || usage.some((r) => r.purpose === "subagent"))
      issues.push("not_single_root_session");
    if (!runs.length || runs.some((r) => !["succeeded", "failed", "cancelled"].includes(r.state)))
      issues.push("run_not_settled");
    if (!usage.some((r) => r.purpose === "main") || usage.some((r) => !routeMatches(r)))
      issues.push("unexpected_or_missing_route");
    if (Object.entries(spec.features).some(([k, v]) => !equal(v, features[k]))) issues.push("features_drift");
    if (recorded) {
      if (
        recorded.group !== "minar" ||
        recorded.binary_sha256 !== observedInputs.staged_binary_sha256 ||
        ["auth", "model", "effort", "stage_commit", "cache_ttl_secs", "context_window"].some(
          (k) => recorded[k] !== spec[k],
        )
      )
        issues.push("launch_controls_drift");
      if (recorded.stop !== "completed" || recorded.exit_code !== 0 || recorded.reward == null)
        issues.push("unverified_grader");
    }
    const metrics = {
      ...tokenTotals(usage, spec.usd_per_million),
      retry_events: retries,
      session_elapsed_ms: integer(start) && integer(end) && end >= start ? end - start : null,
      run_states: mainRuns.map((r) =>
        ["succeeded", "failed", "cancelled", "interrupted", "uncertain"].includes(r.state) ? r.state : "unknown",
      ),
      launch: recorded,
      billed_usd: null,
      responses: analyzeSamples(usage, marks, spec.usd_per_million, start),
    };
    // These are recorded metering observations, not a billed amount or an
    // exhaustive count of physical HTTP attempts.
    if (issues.includes("not_single_root_session") || issues.includes("unexpected_or_missing_route")) {
      metrics.normalized_usd_by_component = null;
      for (const sample of metrics.responses.samples) sample.estimated_usd = null;
    }
    const fingerprint = digest(observedInputs);
    const evidence = {
      source: "minar-sqlite",
      issues,
      observed_features_at_capture: features,
      metrics,
      declared_only: ["image_digest", "stage_commit", "context_window", "cache_ttl_secs", "cache_start", "auth"],
    };
    return {
      version: VERSION,
      kind: "actual",
      fingerprint,
      ...observedInputs,
      evidence,
      evidence_fingerprint: digest({ fingerprint, evidence }),
    };
  } finally {
    db.close();
  }
}

export function compare(base, candidate, change) {
  const a = inputsOf(base, "actual"),
    b = inputsOf(candidate, "actual");
  for (const manifest of [base, candidate]) {
    const { evidence, fingerprint } = manifest;
    if (
      !Array.isArray(evidence?.issues) ||
      !evidence.metrics ||
      digest({ fingerprint, evidence }) !== manifest.evidence_fingerprint
    ) {
      throw new Error("evidence fingerprint mismatch");
    }
  }
  const changes = new Set();
  for (const field of ["task_digest", "grader_digest"]) if (a[field] !== b[field]) changes.add(field);
  if (a.staged_binary_sha256 !== b.staged_binary_sha256 || a.controls.stage_commit !== b.controls.stage_commit)
    changes.add("stage");
  for (const field of CONTROLS.filter((x) => x !== "stage_commit" && x !== "features")) {
    if (!equal(a.controls[field], b.controls[field])) changes.add(field);
  }
  const actualFeatures = [base, candidate].map((m) => featureSnapshot(m.evidence.observed_features_at_capture));
  for (const [x, y] of [[a.controls.features, b.controls.features], actualFeatures]) {
    for (const k of new Set([...Object.keys(x), ...Object.keys(y)])) {
      if (!equal(x[k], y[k])) changes.add("feature:" + k);
    }
  }
  if (change !== "stage" && !/^feature:[a-z][a-z0-9_]{0,63}$/.test(change ?? ""))
    throw new Error("declare exactly one change: stage or feature:<name>");
  const [la, lb] = [base, candidate].map((m) => m.evidence.metrics.launch);
  if (Boolean(la) !== Boolean(lb) || (la?.account_slot ?? null) !== (lb?.account_slot ?? null))
    changes.add("account_slot");
  const differences = [...changes].sort();
  const issues = [...new Set([...base.evidence.issues, ...candidate.evidence.issues])];
  const flag = change.slice("feature:".length);
  const observedChange =
    change === "stage"
      ? a.staged_binary_sha256 !== b.staged_binary_sha256
      : [a.controls.features, b.controls.features, ...actualFeatures].every((f) => Object.hasOwn(f, flag)) &&
        !equal(a.controls.features[flag], b.controls.features[flag]) &&
        !equal(actualFeatures[0][flag], actualFeatures[1][flag]);
  if (!observedChange || differences.length !== 1 || differences[0] !== change)
    issues.push("unexpected_or_missing_change");
  const comparable = !issues.length;
  return {
    comparable,
    differences,
    issues,
    metrics: comparable ? { baseline: base.evidence.metrics, candidate: candidate.evidence.metrics } : null,
    note: "Recorded controls only; one pair does not establish causality. Cost is a shared-rate estimate; retry events are not HTTP attempt counts.",
  };
}

// Each trial is paired independently. Never drop a failed or cheaper run, or
// average incompatible builds, slots, rate tables or ungraded runs.
export function repeat(baselines, candidates, change) {
  if (baselines.length < 3 || baselines.length !== candidates.length)
    throw new Error("need at least three complete pairs");
  const issues = new Set(),
    seen = new Set();
  const slots = new Set(),
    spans = [];
  for (const [i, base] of baselines.entries()) {
    const pair = compare(base, candidates[i], change);
    for (const issue of pair.issues) issues.add(issue);
  }
  for (const group of [baselines, candidates])
    for (const row of group) {
      if (
        row.fingerprint !== group[0].fingerprint ||
        !equal(row.evidence.observed_features_at_capture, group[0].evidence.observed_features_at_capture)
      )
        issues.add("control_drift_between_repeats");
      const launch = row.evidence.metrics.launch;
      if (!launch?.account_slot || launch.stop !== "completed" || launch.reward == null || !integer(launch.elapsed_ms))
        issues.add("unverified_launch");
      else {
        slots.add(launch.account_slot);
        spans.push([launch.started_at_ms, launch.started_at_ms + launch.elapsed_ms]);
        const id = launch.started_at_ms;
        if (seen.has(id)) issues.add("duplicate_launch");
        seen.add(id);
      }
    }
  if (slots.size > 1) issues.add("multiple_account_slots");
  spans.sort((x, y) => x[0] - y[0]);
  if (spans.some(([start], i) => i > 0 && start < spans[i - 1][1])) issues.add("overlapping_trials");
  return {
    comparable: !issues.size,
    issues: [...issues],
    metrics: issues.size ? null : { baseline: distribution(baselines), candidate: distribution(candidates) },
  };
}

export async function main(argv) {
  const [mode, ...args] = argv;
  const flags = {
    plan: ["spec", "task", "binary"],
    actual: ["plan", "spec", "task", "binary", "db", "session"],
    compare: ["base", "candidate", "change"],
    repeat: ["base", "candidate", "change"],
  }[mode];
  if (!flags) throw new Error("use plan, actual, compare or repeat (see docs/development/benchmarks-tools.md)");
  const options = Object.fromEntries(
    flags.map((f) => [f, { type: "string", multiple: mode === "repeat" && f !== "change" }]),
  );
  if (mode === "actual") options.launch = { type: "string" };
  const { values } = parseArgs({ args, options });
  for (const f of flags) if (!values[f]) throw new Error("missing --" + f);
  const json = (file) => JSON.parse(fs.readFileSync(file, "utf8"));
  if (mode === "repeat") return repeat(values.base.map(json), values.candidate.map(json), values.change);
  if (mode === "compare") return compare(json(values.base), json(values.candidate), values.change);
  const definition = { spec: json(values.spec), task: values.task, binary: values.binary };
  return mode === "plan"
    ? plan(definition)
    : observe({
        ...definition,
        planned: json(values.plan),
        dbFile: values.db,
        session: values.session,
        launch: values.launch ? json(values.launch) : null,
      });
}

if (isMain(import.meta.url)) {
  try {
    const result = await main(process.argv.slice(2));
    console.log(JSON.stringify(result, null, 2));
    if (result.comparable === false) process.exitCode = 2;
  } catch (error) {
    // Avoid echoing absolute paths, DB contents or unexpected values in CLI errors.
    console.error(
      error.code
        ? "eval-manifest failed (" + error.code + ")"
        : error instanceof SyntaxError
          ? "invalid JSON"
          : error.message,
    );
    process.exitCode = 1;
  }
}
