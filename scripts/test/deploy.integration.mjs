// Opt-in real Windows build/deploy/rollback test. Keeps all artifacts; never targets 8787.
// node scripts/test/deploy.integration.mjs <commit-A> <commit-B> <absolute-test-root> [<commit-C>]
// A and B have the same database migrations. C has a new one: it adds the backup before a migration to the test.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const [a, b, rootArg, c] = process.argv.slice(2);
for (const commit of [a ?? "", b ?? "", ...(c ? [c] : [])]) assert.match(commit, /^[a-f0-9]{7,40}$/i);
assert.ok(rootArg && path.isAbsolute(rootArg), "Supply an absolute isolated test root");
const root = path.resolve(rootArg),
  home = path.join(root, "home"),
  releases = path.join(root, "releases-v2");
assert.ok(!root.toLowerCase().startsWith(path.join(process.env.USERPROFILE, ".harness").toLowerCase()));
const script = fileURLToPath(new URL("../deploy.ps1", import.meta.url));
const statePath = path.join(home, "deploy-state-18899.json");
const summary = { time: new Date().toISOString(), root, port: 18899, steps: [] };
function ps(command) {
  const p = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", command], {
    encoding: "utf8",
    windowsHide: true,
  });
  assert.equal(p.status, 0, p.stderr);
  return p.stdout.trim();
}
function production() {
  return ps(
    "@(Get-NetTCPConnection -State Listen | Where-Object LocalPort -eq 8787 | Sort-Object LocalAddress | Select-Object LocalAddress,OwningProcess) | ConvertTo-Json -Compress",
  );
}
/**
 * The deployed server must not use anything of the installed one: neither its home, nor the logins, which the credential
 * manager of Windows keeps under one name for every home. A build for tests has another name for them.
 */
function isolated(selectedHome) {
  const inherited = Object.entries(process.env).filter(([name]) => !/^(HARNESS|MINAR|AGY_GW)_/i.test(name));
  return {
    ...Object.fromEntries(inherited),
    HARNESS_HOME: selectedHome,
    HARNESS_DEPLOY_BACKUP_ROOT: path.join(root, "backups"), // the default is a shared folder
    RUSTFLAGS: '--cfg feature="test-support"',
  };
}
const productionBefore = production();
summary.productionBefore = JSON.parse(productionBefore);
async function deploy(commit, extras = [], expected = 0, selectedHome = home) {
  // -SkipCliInstall: the CLI install target is always the user's ~/.harness/bin, not -HarnessHome.
  const args = [
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-File",
    script,
    commit,
    "-Port",
    "18899",
    "-HarnessHome",
    selectedHome,
    "-ReleaseRoot",
    releases,
    // Not the folder of real deployments: they would have to build everything again without RUSTFLAGS.
    "-TargetDir",
    path.join(root, "target"),
    "-LanAddress",
    "none",
    "-SkipCliInstall",
    ...extras,
  ];
  const output = [];
  const child = spawn("powershell.exe", args, { windowsHide: true, env: isolated(selectedHome) });
  child.stdout.on("data", (data) => {
    output.push(data);
    process.stdout.write(data);
  });
  child.stderr.on("data", (data) => {
    output.push(data);
    process.stderr.write(data);
  });
  // Windows Start-Process descendants can inherit pipe handles after PowerShell exits.
  // Await the deploy parent's exit code, not EOF from the long-running service.
  const code = await new Promise((resolve, reject) => {
    child.on("error", reject);
    child.on("exit", resolve);
  });
  child.stdout.destroy();
  child.stderr.destroy();
  const text = Buffer.concat(output).toString("utf8");
  summary.steps.push({ commit, extras, exit: code });
  assert.equal(code, expected, text.slice(-4000));
  assert.equal(production(), productionBefore, "8787 listener changed");
  return text;
}
function state() {
  return JSON.parse(readFileSync(statePath, "utf8"));
}
function history() {
  const text = readFileSync(path.join(home, "deploy-history.jsonl"), "utf8");
  return text
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
}
function migrations(commit) {
  const folder = `${commit}:crates/store/migrations`;
  const args = ["-C", path.dirname(script), "ls-tree", "--full-tree", "--name-only", folder];
  const names = execFileSync("git", args, { encoding: "utf8" });
  assert.match(names, /^0001_/);
  return names;
}
async function health(commit) {
  const r = await fetch("http://127.0.0.1:18899/healthz");
  assert.equal(r.status, 200);
  const body = await r.json();
  assert.ok(body.backend_commit.startsWith(commit), JSON.stringify(body));
}
try {
  assert.equal(migrations(a), migrations(b), "A and B need the same migrations: no rollback crosses a new one");
  if (c) assert.notEqual(migrations(c), migrations(b), "C needs a new migration");
  // Dry-run must not create any artifact in a brand-new alternate root.
  const dryHome = path.join(root, "dry-home");
  await deploy(a, ["-DryRun"], 0, dryHome);
  assert.equal(existsSync(dryHome), false);
  let runningA = false;
  try {
    const r = await fetch("http://127.0.0.1:18899/healthz");
    runningA = r.status === 200 && (await r.json()).backend_commit.startsWith(a);
  } catch {}
  if (!runningA) await deploy(a);
  assert.ok(state().current.commit.startsWith(a));
  await health(a);
  const marker = path.join(home, "data", "deployment-test-marker.txt");
  writeFileSync(marker, "written before the upgrade");
  const authBefore = readFileSync(path.join(home, "auth.key"));
  await deploy(b);
  assert.equal(readFileSync(marker, "utf8"), "written before the upgrade");
  assert.deepEqual(readFileSync(path.join(home, "auth.key")), authBefore);
  assert.equal(history().at(-1).backup, null, "no new migration, no copy of the database");
  assert.ok(Number.isInteger(history().at(-1).stop_to_health_ms));
  await health(b);
  const back = await deploy(a, ["-Rollback"]);
  assert.match(back, /rollback-ok/);
  await health(a);
  // Inject a bad startup argument into ONLY this test home's rollback descriptor.
  // This exercises actual process exit -> automatic restart of the working version.
  const saved = state();
  const broken = structuredClone(saved);
  broken.previous.arguments += " --deliberate-invalid-option fail";
  writeFileSync(statePath, JSON.stringify(broken));
  const failed = await deploy(b, ["-Rollback"], 1);
  assert.match(failed, /auto-rollback-ok/);
  await health(a);
  // Repair only our injected descriptor; deploy-history retains the failure/recovery proof.
  const recovered = state();
  recovered.previous = saved.previous;
  writeFileSync(statePath, JSON.stringify(recovered));
  if (c) {
    await deploy(c);
    await health(c);
    const { backup } = history().at(-1);
    assert.ok(existsSync(path.join(backup, "pre-stop", "data", "database.sqlite")));
    assert.ok(existsSync(path.join(backup, "PRE_MIGRATION")), "later deployments must not delete this backup");
    const refused = await deploy(a, ["-Rollback"], 1);
    assert.match(refused, /Rollback target refused read-only preflight; no process stopped/);
    await health(c);
  }
  const rows = history();
  assert.ok(rows.some((r) => r.result === "deploy-ok"));
  assert.ok(rows.some((r) => r.result === "rollback-ok"));
  assert.ok(rows.some((r) => r.result === "auto-rollback-ok"));
  summary.results = rows.map((r) => ({ commit: r.commit, result: r.result, backup: r.backup }));
  summary.productionUnchanged = production() === productionBefore;
  summary.logFiles = readdirSync(path.join(home, "logs"));
  summary.ok = true;
} finally {
  // Stop only the test instance after verifying PID, path and the exact isolated port.
  if (existsSync(statePath)) {
    const s = state();
    assert.ok(
      path
        .resolve(s.current.exe)
        .toLowerCase()
        .startsWith(releases.toLowerCase() + path.sep),
    );
    const expectedExe = s.current.exe.replaceAll("'", "''");
    ps(
      "$ErrorActionPreference='Stop'; $p=Get-CimInstance Win32_Process -Filter 'ProcessId=" +
        s.process_id +
        "'; if($p){ if($p.ExecutablePath -ine '" +
        expectedExe +
        "'){throw 'wrong cleanup process'}; $owners=@(Get-NetTCPConnection -State Listen | Where-Object LocalPort -eq 18899 | Select-Object -ExpandProperty OwningProcess -Unique); if($owners.Count -ne 1 -or $owners[0] -ne $p.ProcessId){throw 'wrong cleanup listener'}; & taskkill.exe /PID $p.ProcessId /T /F; if($LASTEXITCODE -ne 0){exit $LASTEXITCODE} }",
    );
  }
  summary.productionUnchanged = production() === productionBefore;
  mkdirSync(root, { recursive: true });
  writeFileSync(path.join(root, "integration-result.json"), JSON.stringify(summary, null, 2));
  console.log("Retained result:", path.join(root, "integration-result.json"));
}
