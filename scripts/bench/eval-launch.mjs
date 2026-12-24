// Offline, allowlisted evidence for a private launch directory. Never read the
// environment wholesale, prompts, traces, request headers or Harbor config.

import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { plan } from "./eval-manifest.mjs";

const groups = ["minar", "cc", "pi", "fh", "fh-fixed"];
const sha = (file) => createHash("sha256").update(fs.readFileSync(file)).digest("hex");
const valid = (v, re) => typeof v === "string" && re.test(v);
const optionalReading = (raw) => (raw == null || String(raw).trim() === "" ? null : Number(raw));
export function readLaunch(row) {
  const integer = (n) => Number.isSafeInteger(n) && n >= 0;
  if (
    row?.version !== 1 ||
    !groups.includes(row.group) ||
    !valid(row.model, /^claude-[a-z0-9-]{1,80}$/) ||
    !["low", "medium", "high", "xhigh", "max"].includes(row.effort) ||
    !integer(row.context_window) ||
    !["apikey", "oauth", "unknown"].includes(row.auth) ||
    !(row.account_slot === null || valid(row.account_slot, /^slot_[0-9]{2}$/)) ||
    !(row.quota_remaining_pct === null || (integer(row.quota_remaining_pct) && row.quota_remaining_pct <= 100)) ||
    !(row.cache_ttl_secs === null || integer(row.cache_ttl_secs)) ||
    !(row.stage_commit === null || valid(row.stage_commit, /^[a-f0-9]{40}$/)) ||
    !(row.binary_sha256 === null || valid(row.binary_sha256, /^[a-f0-9]{64}$/)) ||
    !integer(row.started_at_ms) ||
    !(row.elapsed_ms === null || integer(row.elapsed_ms)) ||
    !(row.exit_code === null || (integer(row.exit_code) && row.exit_code <= 255)) ||
    !(row.reward === null || (Number.isFinite(row.reward) && row.reward >= 0 && row.reward <= 1)) ||
    ![null, "completed", "runner_failed", "grader_missing"].includes(row.stop)
  ) {
    throw new Error("invalid launch metadata");
  }
  const {
    version,
    group,
    model,
    effort,
    context_window,
    auth,
    account_slot,
    quota_remaining_pct,
    cache_ttl_secs,
    stage_commit,
    binary_sha256,
    started_at_ms,
    elapsed_ms,
    exit_code,
    reward,
    stop,
  } = row;
  return {
    version,
    group,
    model,
    effort,
    context_window,
    auth,
    account_slot,
    quota_remaining_pct,
    cache_ttl_secs,
    stage_commit,
    binary_sha256,
    started_at_ms,
    elapsed_ms,
    exit_code,
    reward,
    stop,
  };
}
const read = (file) => JSON.parse(fs.readFileSync(file, "utf8"));
function write(file, obj) {
  fs.writeFileSync(file, JSON.stringify(obj, null, 2) + "\n", { mode: 0o600, flag: "wx" });
}

export function startLaunch({ out, group, model, effort, window, task, binary }, env = process.env, now = Date.now()) {
  const minar = group === "minar";
  const auth = minar ? env.MINAR_AUTH || "oauth" : "unknown";
  const slot = env.TLG_ACCOUNT_SLOT ?? null;
  const row = readLaunch({
    version: 1,
    group,
    model,
    effort,
    context_window: Number(window),
    auth,
    account_slot: slot,
    quota_remaining_pct: optionalReading(env.TLG_QUOTA_PCT),
    cache_ttl_secs: minar ? optionalReading(env.MINAR_CACHE_TTL_SECS) : null,
    stage_commit: minar ? (env.MINAR_STAGE_COMMIT ?? null) : null,
    binary_sha256: minar ? sha(binary) : null,
    started_at_ms: now,
    elapsed_ms: null,
    exit_code: null,
    reward: null,
    stop: null,
  });
  let planned;
  if (minar && env.MINAR_EVAL_SPEC) {
    const spec = read(env.MINAR_EVAL_SPEC);
    planned = plan({ spec, task, binary });
    for (const key of ["auth", "model", "effort", "context_window", "stage_commit", "cache_ttl_secs"]) {
      if (row[key] !== spec[key]) throw new Error("launch and plan controls differ: " + key);
    }
  }
  // Reusing a directory can accidentally attach yesterday's reward.
  fs.mkdirSync(out, { mode: 0o700 });
  write(path.join(out, "launch.json"), row);
  if (planned) write(path.join(out, "plan.json"), planned);
  return row;
}

export function finishLaunch({ out, jobs, status }, now = Date.now()) {
  const row = readLaunch(read(path.join(out, "launch.json")));
  const elapsed_ms = now >= row.started_at_ms ? now - row.started_at_ms : null;
  let reward = null;
  // A single freshly-created Harbor job/task only. Never cherry-pick a score
  // from retries or assume exit zero is a successful grading decision.
  const soleDir = (parent) => {
    if (!parent || !fs.lstatSync(parent, { throwIfNoEntry: false })?.isDirectory()) return null;
    const dirs = fs.readdirSync(parent, { withFileTypes: true }).filter((d) => d.isDirectory());
    return dirs.length === 1 ? path.join(parent, dirs[0].name) : null;
  };
  // A failed retry can leave an extra trial *without* reward.txt.
  const trial = soleDir(soleDir(jobs));
  const verifier = trial && path.join(trial, "verifier");
  if (verifier && fs.lstatSync(verifier, { throwIfNoEntry: false })?.isDirectory()) {
    const file = path.join(verifier, "reward.txt");
    const st = fs.lstatSync(file, { throwIfNoEntry: false });
    const raw = st?.isFile() && st.size <= 64 ? fs.readFileSync(file, "utf8").trim() : "";
    if (/^(?:0(?:\.\d+)?|1(?:\.0+)?)$/.test(raw)) reward = Number(raw);
  }
  const exit_code = Number(status);
  const stop = exit_code !== 0 ? "runner_failed" : reward == null ? "grader_missing" : "completed";
  const settled = readLaunch({ ...row, elapsed_ms, exit_code, reward, stop });
  write(path.join(out, "finished.json"), settled);
  return settled;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const [mode, ...args] = process.argv.slice(2);
    const fields =
      mode === "start"
        ? ["out", "group", "model", "effort", "window", "task", "binary"]
        : mode === "finish"
          ? ["out", "jobs", "status"]
          : [];
    const { values } = parseArgs({ args, options: Object.fromEntries(fields.map((k) => [k, { type: "string" }])) });
    if (!fields.length || !fields.every((k) => values[k])) throw new Error();
    if (mode === "start") startLaunch(values);
    else finishLaunch(values);
  } catch {
    console.error("Cannot capture benchmark launch. Check controls, paths and directory uniqueness.");
    process.exitCode = 2;
  }
}
