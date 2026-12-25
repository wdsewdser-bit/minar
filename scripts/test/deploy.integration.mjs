// Opt-in real Windows build/deploy/rollback test. Keeps all artifacts; never targets 8787.
// node scripts/test/deploy.integration.mjs <commit-A> <commit-B> <absolute-test-root>
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const [a, b, rootArg] = process.argv.slice(2);
assert.match(a ?? "", /^[a-f0-9]{7,40}$/i);
assert.match(b ?? "", /^[a-f0-9]{7,40}$/i);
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
  // -Keep: every successful switch below must still have its backup at the final check.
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
    "-Keep",
    "10",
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
async function health(commit) {
  const r = await fetch("http://127.0.0.1:18899/healthz");
  assert.equal(r.status, 200);
  const body = await r.json();
  assert.ok(body.backend_commit.startsWith(commit), JSON.stringify(body));
}
try {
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
  writeFileSync(marker, "isolated deployment backup proof");
  const authBefore = readFileSync(path.join(home, "auth.key"));
  await deploy(b);
  const upgradeBackup = JSON.parse(
    readFileSync(path.join(home, "deploy-history.jsonl"), "utf8").trim().split("\n").at(-1),
  ).backup;
  const snapshot = path.join(upgradeBackup, "pre-stop");
  assert.equal(
    readFileSync(path.join(snapshot, "data", "deployment-test-marker.txt"), "utf8"),
    "isolated deployment backup proof",
  );
  assert.deepEqual(readFileSync(path.join(snapshot, "auth.key")), authBefore);
  assert.ok(existsSync(path.join(snapshot, "config.json")));
  assert.ok(existsSync(path.join(snapshot, "data", "database.sqlite")));
  assert.match(
    readFileSync(path.join(home, "deploy-history.jsonl"), "utf8").trim().split("\n").at(-1),
    /"stop_to_health_ms":[0-9]+/,
  );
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
  const rows = readFileSync(path.join(home, "deploy-history.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
  assert.ok(rows.some((r) => r.result === "deploy-ok"));
  assert.ok(rows.some((r) => r.result === "rollback-ok"));
  assert.ok(rows.some((r) => r.result === "auto-rollback-ok"));
  for (const row of rows.filter((r) => r.result === "deploy-ok" || r.result === "rollback-ok")) {
    assert.ok(existsSync(path.join(row.backup, "pre-stop")));
  }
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
