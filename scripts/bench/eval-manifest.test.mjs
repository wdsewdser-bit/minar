import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { compare, observe, plan } from "./eval-manifest.mjs";

const script = fileURLToPath(new URL("./eval-manifest.mjs", import.meta.url));
const migrationDir = fileURLToPath(new URL("../../crates/store/migrations/", import.meta.url));
const migrationSql = fs
  .readdirSync(migrationDir)
  .filter((f) => f.endsWith(".sql"))
  .sort()
  .map((f) => {
    const sql = fs.readFileSync(path.join(migrationDir, f), "utf8");
    // Match the session rebuild in crates/store/src/migrate.rs: keep views
    // referencing session while its replacement has a temporary table name.
    return f === "0032_thinking_persistent.sql"
      ? "PRAGMA foreign_keys=OFF; PRAGMA legacy_alter_table=ON;\n" +
          sql +
          "\nPRAGMA legacy_alter_table=OFF; PRAGMA foreign_keys=ON;"
      : sql;
  })
  .join("\n");
const ROOT_SESSION = "ses_local_should_not_appear";
const spec = (on = false) => ({
  task_id: "tinyledger-v6s",
  image_digest: "sha256:" + "1".repeat(64),
  backend: "claude-bridge",
  provider: "claude-bridge",
  model: "claude-sonnet-fixture",
  effort: "high",
  context_window: 256000,
  cache_ttl_secs: 300,
  cache_start: "cold",
  auth: "apikey",
  stage_commit: "a".repeat(40),
  features: { receipt_facts: on },
  usd_per_million: { input_uncached: 3, cache_read: 0.3, cache_write_5m: 3.75, cache_write_1h: 6, output_total: 15 },
});

function fixture(t, { on = false, route = "claude-sonnet-fixture", cache = "split", child = false } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "minar-eval-manifest-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  for (const folder of ["environment", "tests"]) fs.mkdirSync(path.join(root, folder));
  for (const [name, value] of Object.entries({
    "task.toml": "[task]",
    "instruction.md": "fixture",
    "environment/Dockerfile": "FROM scratch",
    "tests/test.sh": "test fixture",
    harness: "fake staged executable bytes",
  })) {
    fs.writeFileSync(path.join(root, name), value);
  }
  const dbFile = path.join(root, "private.sqlite");
  const db = new DatabaseSync(dbFile);
  // A fixture need not survive a power loss, and the migrations wait for the disk at every statement.
  db.exec("PRAGMA synchronous=OFF");
  db.exec(migrationSql);
  assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
  db.exec("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','/secret/private/task','w',0)");
  db.prepare("INSERT INTO stream(id,kind) VALUES(?,'session')").run(ROOT_SESSION);
  db.prepare(`INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
              VALUES(?,'w','local private prompt','claude-bridge',? ,?,'{}','{}','idle',0,0)`).run(
    ROOT_SESSION,
    route,
    JSON.stringify({ soft_gate: true, ...(on ? { receipt_facts: true } : {}) }),
  );
  db.prepare(`INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
              VALUES('run',?,1,'med','claude-bridge',?,'high','succeeded','{}','{}',0,100)`).run(ROOT_SESSION, route);
  db.prepare(`INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,input_uncached,cache_write_5m,cache_write_1h,cache_read,output_total,
              native_json,cost_policy_json,finalized_at_ms,purpose,provider_id,model_id,cache_write_total)
              VALUES('u','run','private-request-id','private-quota','reported',100000,?,NULL,200000,50000,?,'{}',100,'main','claude-bridge',?,100000)`).run(
    cache === "unknown" ? null : 100000,
    JSON.stringify({ secret: "synthetic-secret-never-emit", partial: cache === "partial" }),
    route,
  );
  db.prepare(`INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
              VALUES('e',?,1,'provider.warning',1,50,'run','{"code":"NETWORK_RETRY"}')`).run(ROOT_SESSION);
  if (child) {
    db.exec("INSERT INTO stream(id,kind) VALUES('child','session')");
    db.prepare(`INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES('child','w',?,'child','claude-bridge',?,'{}','{}','{}','idle',0,0)`).run(ROOT_SESSION, route);
  }
  db.close();
  return { spec: spec(on), task: root, binary: path.join(root, "harness"), dbFile, session: ROOT_SESSION };
}

const actual = (f, planned = plan(f)) => observe({ ...f, planned });

test("same controls and one observed feature change produce deterministic pair fingerprints", async (t) => {
  const a = fixture(t),
    b = fixture(t, { on: true });
  const before = fs.readFileSync(a.dbFile);
  const base = await actual(a),
    candidate = await actual(b);
  const pair = compare(base, candidate, "feature:receipt_facts");
  assert.equal(pair.comparable, true);
  assert.deepEqual(pair.differences, ["feature:receipt_facts"]);
  assert.equal(pair.metrics.baseline.usage_rows, 1);
  assert.equal(pair.metrics.baseline.retry_events, 1);
  assert.deepEqual(pair.metrics.baseline.normalized_usd_by_component, {
    input_uncached: 0.3,
    cache_read: 0.06,
    cache_write_5m: 0.375,
    cache_write_1h: 0,
    output_total: 0.75,
  });
  assert.deepEqual(await actual(a), base);
  assert.deepEqual(fs.readFileSync(a.dbFile), before);
  assert.doesNotMatch(JSON.stringify(base), /private|synthetic-secret|ses_local|\.sqlite|instruction\.md/);
});

test("rejects different grader, cache TTL, window, price, route, missing expected flip and plan drift", async (t) => {
  const a = fixture(t),
    b = fixture(t, { on: true });
  const base = await actual(a);
  for (const [changes, key] of [
    [{ cache_ttl_secs: 3600 }, "cache_ttl_secs"],
    [{ context_window: 128000 }, "context_window"],
    [{ usd_per_million: { ...b.spec.usd_per_million, input_uncached: 9 } }, "usd_per_million"],
  ]) {
    const candidate = await actual({ ...b, spec: { ...b.spec, ...changes } });
    const pair = compare(base, candidate, "feature:receipt_facts");
    assert.equal(pair.comparable, false);
    assert.ok(pair.differences.includes(key));
    assert.equal(pair.metrics, null);
  }
  const prior = plan(b);
  fs.appendFileSync(path.join(b.task, "tests/test.sh"), "new expectation");
  const drifted = await actual(b, prior);
  assert.ok(drifted.evidence.issues.includes("plan_inputs_drift"));
  const pair = compare(base, drifted, "feature:receipt_facts");
  assert.ok(pair.differences.includes("grader_digest"));
  assert.equal(pair.comparable, false);

  const wrong = await actual(fixture(t, { on: true, route: "different-model" }));
  assert.ok(wrong.evidence.issues.includes("unexpected_or_missing_route"));
  assert.equal(wrong.evidence.metrics.normalized_usd_by_component, null);
  assert.equal(compare(base, wrong, "feature:receipt_facts").comparable, false);
  assert.equal(compare(base, base, "feature:receipt_facts").comparable, false);
});

test("unknown or partial costs stay unknown; excludes child sessions, known config drift and edited manifests", async (t) => {
  const base = await actual(fixture(t));
  const f = fixture(t, { on: true });
  const planOn = plan(f);
  const configMismatch = await actual({ ...f, spec: spec(false) }, planOn);
  assert.ok(configMismatch.evidence.issues.includes("features_drift"));
  for (const cache of ["unknown", "partial"]) {
    const row = await actual(fixture(t, { on: true, cache }));
    assert.equal(row.evidence.metrics.normalized_usd_by_component, null);
    assert.ok(row.evidence.metrics.unknown_or_partial_rows + row.evidence.metrics.unknown_cache_split_rows);
    assert.equal(compare(base, row, "feature:receipt_facts").comparable, true);
  }
  const child = await actual(fixture(t, { on: true, child: true }));
  assert.ok(child.evidence.issues.includes("not_single_root_session"));
  assert.equal(compare(base, child, "feature:receipt_facts").comparable, false);
  assert.throws(() => compare(base, { ...child, fingerprint: "0".repeat(64) }, "stage"), /fingerprint mismatch/);
  assert.throws(() => compare(planOn, child, "stage"), /actual manifest/);
});

test("CLI plan does not need SQLite; actual and compare are offline and enforce non-comparable exit status", (t) => {
  const f = fixture(t);
  const specFile = path.join(f.task, "local-spec.json");
  const planFile = path.join(f.task, "local-plan.json");
  const actualFile = path.join(f.task, "local-actual.json");
  fs.writeFileSync(specFile, JSON.stringify(f.spec));
  const common = ["--spec", specFile, "--task", f.task, "--binary", f.binary];
  fs.writeFileSync(planFile, execFileSync(process.execPath, [script, "plan", ...common]));
  fs.writeFileSync(
    actualFile,
    execFileSync(process.execPath, [
      script,
      "actual",
      "--plan",
      planFile,
      ...common,
      "--db",
      f.dbFile,
      "--session",
      f.session,
    ]),
  );
  const outcome = spawnSync(
    process.execPath,
    [script, "compare", "--base", actualFile, "--candidate", actualFile, "--change", "stage"],
    { encoding: "utf8" },
  );
  assert.equal(outcome.status, 2, outcome.stderr);
  assert.equal(JSON.parse(outcome.stdout).comparable, false);
});

test("an omitted feature or different commit label alone is not an observed change", async (t) => {
  const a = fixture(t),
    b = fixture(t);
  const base = await actual(a);
  const omitted = await actual({ ...b, spec: { ...b.spec, features: {} } });
  assert.equal(compare(base, omitted, "feature:receipt_facts").comparable, false);

  b.spec.stage_commit = "b".repeat(40);
  assert.equal(compare(base, await actual(b), "stage").comparable, false);
  fs.appendFileSync(b.binary, "new build bytes");
  const candidate = await actual(b);
  assert.equal(compare(base, candidate, "stage").comparable, true);
  assert.throws(
    () =>
      compare(
        base,
        {
          ...candidate,
          evidence: {
            ...candidate.evidence,
            metrics: { usage_rows: 9001 },
          },
        },
        "stage",
      ),
    /evidence fingerprint mismatch/,
  );
});

test("offline response evidence is separate from aggregate usage, raw IDs and HTTP attempts", async (t) => {
  const f = fixture(t);
  const db = new DatabaseSync(f.dbFile);
  const sample = {
    key: "a".repeat(64),
    has_content: true,
    calls: { "anonymous-1": "read", "anonymous-2": "read" },
    started_at_ms: 4,
    observed_at_ms: 40,
    input: 90000,
    read: 100000,
    write: 100000,
    short: 100000,
    output: 25000,
  };
  db.prepare("UPDATE usage SET native_json=json_set(native_json,'$.response_samples',json(?))").run(
    JSON.stringify({
      samples: [
        sample,
        {
          ...sample,
          key: "b".repeat(64),
          calls: {},
          started_at_ms: 60,
          observed_at_ms: 90,
          input: 10000,
          write: 0,
          short: 0,
        },
      ],
    }),
  );
  db.prepare(
    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES('w',?,2,'context.activated',1,50,'run',?)",
  ).run(ROOT_SESSION, JSON.stringify({ reason: "skeletal_handoff", body: "private text" }));
  db.close();
  const manifest = await actual(f),
    m = manifest.evidence.metrics;
  assert.equal(m.usage_rows, 1);
  assert.equal(m.session_elapsed_ms, 100);
  assert.equal(m.responses.reconciled_count, 2);
  assert.equal(m.responses.http_attempts, null);
  assert.equal(m.responses.samples[0].batch, 2);
  assert.equal(m.responses.samples[0].duration_ms, 36);
  assert.equal(m.responses.samples[1].kind, "no_tool");
  assert.deepEqual(m.responses.markers, [{ kind: "window", at_ms: 50 }]);
  assert.doesNotMatch(JSON.stringify(manifest), /anonymous-|private text|a{64}|b{64}/);
  assert.equal((await actual(fixture(t))).evidence.metrics.responses.observed, null);
});

test("launch captures only allowlisted controls and a unique grader result; repeated pairs reject overlaps and duplicates", async (t) => {
  const { startLaunch, finishLaunch } = await import("./eval-launch.mjs");
  const { repeat } = await import("./eval-manifest.mjs");
  const a = fixture(t),
    b = fixture(t, { on: true });
  const trial = async (f, n, start, score) => {
    const out = path.join(f.task, "run-" + n);
    const jobs = path.join(out, "jobs");
    const specFile = path.join(f.task, "local-spec.json");
    fs.writeFileSync(specFile, JSON.stringify(f.spec));
    const env = {
      MINAR_AUTH: "apikey",
      MINAR_CACHE_TTL_SECS: "300",
      MINAR_STAGE_COMMIT: f.spec.stage_commit,
      MINAR_EVAL_SPEC: specFile,
      TLG_ACCOUNT_SLOT: "slot_02",
      TLG_QUOTA_PCT: "95",
      FAKE_API_KEY: "must-not-echo",
    };
    const params = {
      out,
      group: "minar",
      model: f.spec.model,
      effort: f.spec.effort,
      window: "256000",
      task: f.task,
      binary: f.binary,
    };
    const initial = startLaunch(params, env, start);
    assert.equal(initial.quota_remaining_pct, 95);
    assert.throws(() => startLaunch(params, env, start), /EEXIST/);
    assert.throws(
      () => startLaunch(params, { ...env, TLG_ACCOUNT_SLOT: "real@example.com" }, start),
      /invalid launch metadata/,
    );
    assert.throws(
      () => startLaunch(params, { ...env, MINAR_CACHE_TTL_SECS: "3600" }, start),
      /launch and plan controls differ/,
    );
    for (const s of score) {
      const folder = path.join(jobs, "job", "trial-" + s, "verifier");
      fs.mkdirSync(folder, { recursive: true });
      fs.writeFileSync(path.join(folder, "reward.txt"), String(s));
    }
    const launch = finishLaunch({ out, jobs, status: 0 }, start + 100);
    const manifest = await actual({ ...f, launch });
    assert.doesNotMatch(JSON.stringify(manifest), /must-not-echo|@|real\.sqlite/);
    return manifest;
  };
  const base = [],
    candidate = [];
  for (let i = 0; i < 3; i++) {
    base.push(await trial(a, i, i * 1000, [0.5 + i * 0.1]));
    candidate.push(await trial(b, i, i * 1000 + 200, [1]));
  }
  const change = "feature:receipt_facts";
  assert.throws(() => repeat(base.slice(0, 2), candidate.slice(0, 2), change), /three complete pairs/);
  const result = repeat(base, candidate, change);
  assert.equal(result.comparable, true);
  assert.deepEqual(result.metrics.baseline.reward, { min: 0.5, median: 0.6, max: 0.7 });
  assert.equal(result.metrics.baseline.responses, null);
  assert.ok(repeat([base[0], base[0], base[2]], candidate, change).issues.includes("duplicate_launch"));
  assert.ok(
    repeat(base, [await trial(b, 3, 10, [0.8]), ...candidate.slice(1)], change).issues.includes("overlapping_trials"),
  );
  const failed = await trial(b, 4, 5000, [0.4, 0.9]);
  assert.equal(failed.evidence.metrics.launch.reward, null);
  assert.ok(compare(base[0], failed, change).issues.includes("unverified_grader"));
});

test("runner dry run never invokes a provider; both transports use mounted files, not token arguments", (t) => {
  if (process.platform === "win32") return t.skip("WSL launcher");
  const dir = path.dirname(script);
  const sh = path.join(dir, "run_minar_main.sh");
  const launch = path.join(dir, "longtask/launch_tl_mainminar.sh");
  const runner = fs.readFileSync(sh, "utf8");
  assert.doesNotMatch(runner, /--ae CLAUDE|TOKEN=\$\(|\bcat .*oauth/);
  for (const file of [sh, launch, path.join(dir, "minar_run_oauth.sh"), path.join(dir, "minar_run_apikey.sh")])
    execFileSync("bash", ["-n", file]);
  for (const auth of ["apikey", "oauth"]) {
    const env = {
      PATH: process.env.PATH,
      TLG_DRY_RUN: "1",
      TLG: auth === "oauth" ? "cc minar" : "minar",
      MINAR_AUTH: auth,
      MINAR_AUTH_FILE: "/private/must-not-echo",
      CLAUDE_CODE_OAUTH_TOKEN: "must-not-echo",
    };
    const text = execFileSync("bash", [launch, "offline", "v6s"], { env, encoding: "utf8" });
    assert.match(text, /schedule=serial/);
    assert.match(text, /read-only/);
    assert.doesNotMatch(text, /must-not-echo/);
    assert.equal(spawnSync("bash", [sh, "fake", "deny", "--agent-env=bad"], { env }).status, 2);
  }
});

test("blank readings stay unknown; an ungraded retry invalidates even one successful reward", async (t) => {
  const { startLaunch, finishLaunch } = await import("./eval-launch.mjs");
  const f = fixture(t),
    out = path.join(f.task, "blank"),
    jobs = path.join(out, "jobs");
  const row = startLaunch(
    { out, group: "minar", model: f.spec.model, effort: "high", window: 256000, binary: f.binary },
    { MINAR_CACHE_TTL_SECS: "", TLG_QUOTA_PCT: "  " },
    1,
  );
  assert.equal(row.quota_remaining_pct, null);
  assert.equal(row.cache_ttl_secs, null);
  fs.mkdirSync(path.join(jobs, "job", "aborted"), { recursive: true });
  const verifier = path.join(jobs, "job", "graded", "verifier");
  fs.mkdirSync(verifier, { recursive: true });
  fs.writeFileSync(path.join(verifier, "reward.txt"), "1");
  const done = finishLaunch({ out, jobs, status: 0 }, 100);
  assert.equal(done.stop, "grader_missing");
  assert.equal(done.reward, null);
});
