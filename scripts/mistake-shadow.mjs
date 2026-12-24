// Offline only. Input is an ordered, normalized fixture, NOT Minar events or tool text.
import { pathToFileURL } from "node:url";

const MAX_STREAMS = 32;
const MAX_GOALS = 16;
const id = (n) => Number.isSafeInteger(n) && n > 0;
const ids = (xs) =>
  Array.isArray(xs) && xs.length > 0 && xs.length <= 64 && [...xs].every(id) && new Set(xs).size === xs.length;
const sameSet = (a, b) => ids(b) && a.length === b.length && a.every((x) => b.includes(x));

// One in-memory stream per actor, not per project, branch, or native window.
// A boundary discards old evidence, even if the old scope labels later return.
function streamFor(streams, row) {
  if (!id(row.session) || !id(row.actor)) {
    streams.clear(); // Cannot tell which stream a missing boundary would affect.
    return;
  }
  const key = [row.session, row.actor].join(":");
  if (
    row.kind === "reset" ||
    row.source !== "host" ||
    row.owner !== "clear" ||
    ![row.task, row.stage, row.version, row.window].every(id)
  ) {
    streams.delete(key);
    return;
  }
  const epoch = [row.task, row.stage, row.version].join(":");
  let stream = streams.get(key);
  if (!stream && streams.size >= MAX_STREAMS) streams.delete(streams.keys().next().value);
  if (stream?.epoch !== epoch || row.window < stream.window) {
    stream = { epoch, goals: new Map() };
    streams.set(key, stream);
  }
  stream.window = row.window;
  return stream.goals;
}

function observe(goals, row) {
  const regex = row.form === "js-string" || row.form === "js-escaped";
  const glob = row.form === "mixed-glob" || row.form === "isolated-glob";
  if ((!regex && !glob) || !id(row.target) || !["probe", "result"].includes(row.kind)) {
    goals.clear();
    return;
  }
  const key = [row.target, regex ? "regex" : "glob"].join(":");
  const prior = goals.get(key);
  const probe = row.kind === "probe";
  // A newer result supersedes this observation unless it proves a fresh pair.
  // A probe, by contrast, never learns from the action's eventual outcome.
  if (!probe) goals.delete(key);
  if (
    row.intent !== "normal" ||
    !id(row.action) ||
    !ids(row.required) ||
    (glob && (!id(row.optional) || row.required.includes(row.optional)))
  )
    return;

  const original = regex ? row.form === "js-string" : row.form === "mixed-glob";
  const reason = regex ? "invalid-regex" : "glob-error";
  const sameGoal = prior && sameSet(prior.required, row.required) && (regex || prior.optional === row.optional);
  if (probe) {
    if (["status", "reason", "completed", "repairOf", "failedItem"].some((k) => k in row)) return;
    if (original && sameGoal && prior.replacement && prior.action === row.action) {
      return { failure: prior.failure, replacement: prior.replacement };
    }
    return;
  }
  if (
    original &&
    row.status === "failed" &&
    row.reason === reason &&
    row.repairOf == null &&
    row.completed == null &&
    (regex ? row.failedItem == null : row.failedItem === row.optional)
  ) {
    if (goals.size >= MAX_GOALS) goals.delete(goals.keys().next().value);
    goals.set(key, {
      action: row.action,
      required: [...row.required],
      optional: glob ? row.optional : undefined,
      failure: { seq: row.seq, window: row.window, reason },
    });
    return;
  }

  // A different script returning ok, or a successful outer wrapper, isn't proof.
  // completed lists checked matches (regex) or successfully finished required items (glob).
  if (
    original ||
    !sameGoal ||
    row.repairOf !== prior.failure.seq ||
    row.action === prior.action ||
    !sameSet(prior.required, row.completed)
  )
    return;
  const verified = regex
    ? row.status === "ok" && row.reason == null && row.failedItem == null
    : row.status === "partial" && row.reason === reason && row.failedItem === row.optional;
  if (verified) {
    prior.replacement = { seq: row.seq, window: row.window, form: row.form, status: row.status };
    goals.set(key, prior);
  }
}

// Returns labels only. Nothing is injected, persisted, promoted to a user rule,
// sent to a model, executed, or denied. Probe labels use strictly earlier results.
export function replay(rows) {
  const streams = new Map();
  const labels = [];
  let last = 0;
  for (const row of rows) {
    if (!id(row?.seq) || row.seq <= last) throw new Error("Expected increasing event ordinals");
    last = row.seq;
    const goals = streamFor(streams, row);
    const pair = goals && observe(goals, row);
    if (row.kind === "probe") {
      labels.push({
        seq: row.seq,
        before: "silent",
        after: pair ? "candidate" : "silent",
        authority: "none",
        ...pair,
      });
    }
  }
  return labels;
}

// Synthetic ordinals only. An optional item still fails after isolation; all
// required items succeed. That is NOT a successful retry of the optional item.
export function example() {
  const common = {
    session: 1,
    actor: 1,
    task: 1,
    stage: 1,
    version: 1,
    window: 1,
    source: "host",
    owner: "clear",
    intent: "normal",
    kind: "result",
  };
  const js = { ...common, target: 1, action: 1, form: "js-string", required: [1] };
  const glob = {
    ...common,
    target: 2,
    action: 3,
    form: "mixed-glob",
    required: [2, 3],
    optional: 4,
  };
  const globError = { status: "failed", reason: "glob-error", failedItem: 4 };
  return [
    { ...js, seq: 1, status: "failed", reason: "invalid-regex" },
    { ...js, seq: 2, action: 2, form: "js-escaped", repairOf: 1, status: "ok", completed: [1] },
    { ...js, seq: 3, kind: "probe" },
    { ...glob, seq: 4, ...globError },
    { ...glob, seq: 5, window: 2, kind: "probe" },
    { ...glob, seq: 6, window: 2, ...globError },
    {
      ...glob,
      seq: 7,
      window: 2,
      action: 4,
      form: "isolated-glob",
      repairOf: 6,
      status: "partial",
      reason: "glob-error",
      failedItem: 4,
      completed: [2, 3],
    },
    { ...glob, seq: 8, window: 3, kind: "probe" },
    { ...glob, seq: 9, window: 3, version: 2, kind: "probe" },
  ];
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  console.log(JSON.stringify({ input: "synthetic", labels: replay(example()) }, null, 2));
}
