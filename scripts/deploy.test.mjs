import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("../", import.meta.url));
const script = path.join(repo, "scripts/deploy.ps1");
const git = spawnSync("git", ["rev-parse", "HEAD"], { cwd: repo, encoding: "utf8" });
assert.equal(git.status, 0, git.stderr);
const commit = git.stdout.trim();
const root = mkdtempSync(path.join(tmpdir(), "harness-deploy-test-"));
// Fixtures/logs intentionally retained for inspection. Never use the real .harness.
console.log("Retained test fixtures:", root);
function run(name, extra = []) {
  const home = path.join(root, name, "home");
  const releases = path.join(root, name, "releases");
  const p = spawnSync(
    "powershell.exe",
    [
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
      home,
      "-ReleaseRoot",
      releases,
      "-LanAddress",
      "none",
      ...extra,
    ],
    { cwd: repo, encoding: "utf8", timeout: 30000, windowsHide: true },
  );
  assert.ifError(p.error);
  return { p, home, releases, output: p.stdout + p.stderr };
}

test("DryRun plans deployment without creating even its home/release directories", () => {
  const r = run("dry", ["-DryRun"]);
  assert.equal(r.p.status, 0, r.output);
  assert.match(r.output, /DRY RUN/);
  assert.match(r.output, /DRY RUN CLI:.*harness.exe/);
  assert.match(r.output, /USER Path only/);
  assert.match(
    r.output,
    /wait for idle -> database-only online SQLite snapshot, only if the target has unapplied migrations .* -> recheck idle -> verify\/stop owner -> start hidden/,
  );
  assert.match(r.output, /healthz\/session\.list\/decision\.get\/cache\.keepalive\.get smoke/);
  assert.equal(existsSync(r.home), false);
  assert.equal(existsSync(r.releases), false);
});
test("Force with DryRun still neither creates files nor attempts a stop", () => {
  const r = run("dry-force", ["-DryRun", "-Force", "-IdleWaitSeconds", "0"]);
  assert.equal(r.p.status, 0, r.output);
  assert.match(r.output, /DRY RUN: no directories, locks, builds, backups, history writes, process starts or stops/);
  assert.equal(existsSync(r.home), false);
  assert.equal(existsSync(r.releases), false);
});
test("Rollback without prior state fails unattended and does not create directories", () => {
  const r = run("no-previous", ["-Rollback", "-DryRun"]);
  assert.equal(r.p.status, 1, r.output);
  assert.match(r.output, /No previous release/);
  assert.equal(existsSync(r.home), false);
});
test("Rollback requires the expected previous commit, even in DryRun", () => {
  const home = path.join(root, "mismatch", "home");
  mkdirSync(home, { recursive: true });
  const state = JSON.stringify({ current: { commit }, previous: { commit: "0".repeat(40) } });
  const f = path.join(home, "deploy-state-18899.json");
  writeFileSync(f, state);
  const r = run("mismatch", ["-Rollback", "-DryRun"]);
  assert.equal(r.p.status, 1, r.output);
  assert.match(r.output, /Rollback target mismatch/);
  assert.equal(readFileSync(f, "utf8"), state);
  assert.equal(existsSync(path.join(home, "deploy-history.jsonl")), false);
});
test("Rollback DryRun also plans CLI/PATH repointing without modifying state or user PATH", () => {
  const home = path.join(root, "rollback-plan", "home");
  mkdirSync(home, { recursive: true });
  const exe = path.join(root, "rollback-plan", "old-release", "harness.exe");
  const state = JSON.stringify({
    current: { commit: "1".repeat(40) },
    previous: { commit, exe, release: path.dirname(exe) },
  });
  const file = path.join(home, "deploy-state-18899.json");
  writeFileSync(file, state);
  const result = run("rollback-plan", ["-Rollback", "-DryRun"]);
  assert.equal(result.p.status, 0, result.output);
  assert.match(result.output, /Rollback target=/);
  assert.ok(result.output.includes(exe));
  assert.match(result.output, /DRY RUN CLI:/);
  assert.equal(readFileSync(file, "utf8"), state);
  assert.equal(existsSync(path.join(home, "deploy-history.jsonl")), false);
});

test("Missing mandatory commit exits without an interactive prompt", () => {
  const p = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-File", script], {
    encoding: "utf8",
    timeout: 10000,
    windowsHide: true,
  });
  assert.ifError(p.error);
  assert.notEqual(p.status, 0);
  assert.match(p.stderr, /Commit|NonInteractive/);
});
test("Incomplete release is preserved and fails before any stop or backup", () => {
  const release = path.join(root, "incomplete", "releases", commit.slice(0, 12));
  mkdirSync(release, { recursive: true });
  const sentinel = path.join(release, "DO-NOT-DELETE.txt");
  writeFileSync(sentinel, "preserve");
  const r = run("incomplete");
  assert.equal(r.p.status, 1, r.output);
  assert.match(r.output, /Incomplete release retained/);
  assert.equal(readFileSync(sentinel, "utf8"), "preserve");
  const rows = readFileSync(path.join(r.home, "deploy-history.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
  assert.equal(rows.length, 1);
  assert.equal(rows[0].result, "failed");
  assert.equal(rows[0].backup, null);
});

test("Atomic state replacement works on Windows PowerShell 5.1 and retains the previous state", () => {
  const target = path.join(root, "state-atomic.json");
  const source = readFileSync(script, "utf8");
  const func = source.slice(source.indexOf("function JsonWrite("), source.indexOf("function WriteHistory("));
  const code =
    "$ErrorActionPreference='Stop'; $RunId='test'; $Utf8=New-Object Text.UTF8Encoding($false); " +
    func +
    "\nJsonWrite '" +
    target.replaceAll("'", "''") +
    "' @{value=1}; JsonWrite '" +
    target.replaceAll("'", "''") +
    "' @{value=2}";
  const p = spawnSync(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { encoding: "utf8", timeout: 10000, windowsHide: true },
  );
  assert.ifError(p.error);
  assert.equal(p.status, 0, p.stdout + p.stderr);
  assert.equal(JSON.parse(readFileSync(target, "utf8")).value, 2);
  const backups = readdirSync(root).filter((f) => f.startsWith("state-atomic.json.") && f.endsWith(".previous"));
  assert.equal(backups.length, 1);
  assert.equal(JSON.parse(readFileSync(path.join(root, backups[0]), "utf8")).value, 1);
});

function isolatedFunctionCheck(name, setup, expression, expected) {
  const source = readFileSync(script, "utf8");
  const start = source.indexOf("function " + name + "(");
  assert.ok(start >= 0);
  const end = source.indexOf("\nfunction ", start + 1);
  const func = source.slice(start, end < 0 ? source.length : end);
  const code =
    "$ErrorActionPreference='Stop'; $Port=18899; " +
    setup +
    "; " +
    func +
    "; try { " +
    expression +
    "; throw 'Expected rejection' } catch { if($_.Exception.Message -notlike '*" +
    expected +
    "*'){throw}; Write-Output 'Safe rejection verified' }";
  const p = spawnSync(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { encoding: "utf8", timeout: 15000, windowsHide: true },
  );
  assert.ifError(p.error);
  assert.equal(p.status, 0, p.stdout + p.stderr);
  assert.match(p.stdout, /Safe rejection verified/);
}
test("CLI install stages binary, renames old file, and modifies only mocked user PATH without duplicates", () => {
  const source = readFileSync(script, "utf8");
  const func = source.slice(source.indexOf("function InstallCli("), source.indexOf("function KeeperEndpoint"));
  const bin = path.join(root, "cli-install", "bin");
  mkdirSync(bin, { recursive: true });
  const exe = path.join(root, "cli-install", "release.exe");
  writeFileSync(exe, "new executable");
  writeFileSync(path.join(bin, "harness.exe"), "old locked executable placeholder");
  const quote = (s) => "'" + s.replaceAll("'", "''") + "'";
  const code =
    "$ErrorActionPreference='Stop';$DryRun=$false;$RunId='test';$script:user='existing-user-dir';$script:sets=0;function Log($m){};function GetUserPath{return $script:user};function SetUserPath($v){$script:user=$v;$script:sets++};" +
    func +
    "\nInstallCli ([pscustomobject]@{exe=" +
    quote(exe) +
    "}) " +
    quote(bin) +
    ";InstallCli ([pscustomobject]@{exe=" +
    quote(exe) +
    "}) " +
    quote(bin) +
    ';if($script:sets -ne 1){throw "duplicate PATH update"};if($script:user -ne ' +
    quote("existing-user-dir;" + bin) +
    '){throw "wrong user PATH"}';
  const p = spawnSync(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { cwd: repo, encoding: "utf8", timeout: 15000, windowsHide: true },
  );
  assert.ifError(p.error);
  assert.equal(p.status, 0, p.stdout + p.stderr);
  assert.equal(readFileSync(path.join(bin, "harness.exe"), "utf8"), "new executable");
  assert.ok(readdirSync(bin).some((f) => f.endsWith(".previous")));
  assert.match(source, /Smoke \$NewProcess \$Target\.commit\s+InstallCli \$Target/);
  // Recovery must stop and rethrow if its smoke fails, before repointing the CLI.
  assert.match(
    source,
    /Smoke \$restored \$Previous\.commit\s*\}\s*catch\s*\{\s*StopOwned \$restored\s+throw\s*\}\s*InstallCli \$Previous/,
  );
});

test("Port with multiple owners is refused before process inspection", () => {
  isolatedFunctionCheck(
    "InspectCurrent",
    "function Get-HarnessListenerIds { @(101,102) }; function Get-CimInstance { throw 'must not inspect' }",
    "InspectCurrent $null",
    "multiple owners",
  );
});
test("A non-Harness owner is never adopted or stopped", () => {
  isolatedFunctionCheck(
    "InspectCurrent",
    "function Get-HarnessListenerIds { @(101) }; function Get-CimInstance { param($ClassName,$Filter); [pscustomobject]@{Name='node.exe';ProcessId=101} }",
    "InspectCurrent $null",
    "not an inspectable harness.exe",
  );
});

test("retention deletes only older deploy backups of the same port", { skip: process.platform !== "win32" }, () => {
  const root = mkdtempSync(path.join(tmpdir(), "harness-retention-"));
  const releases = path.join(root, "releases");
  mkdirSync(releases);
  const name = (day, port) => `backup-pre-202611${day}T000000000-abcdefabcdef-202611${day}T000000000-${port}-0123abcd`;
  const all = [name("01", 8787), name("02", 8787), name("03", 8787), name("01", 18900), "backup-pre-manual"];
  for (const dir of all) mkdirSync(path.join(root, dir, "pre-stop"), { recursive: true });
  const command = `$ast=[Management.Automation.Language.Parser]::ParseFile('${script}',[ref]$null,[ref]$null);
    $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Retention'},$true);
    function Log($m){}; Invoke-Expression $fn.Extent.Text; $HarnessHome='${root}'; $ReleaseRoot='${releases}'; $Port=8787; $Keep=2; Retention`;
  const run = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", command], { encoding: "utf8" });
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(readdirSync(root).sort(), [...all.slice(1), "releases"].sort());
  rmSync(root, { recursive: true, force: true });
});

test("Keep defaults to 1 and honors HARNESS_DEPLOY_KEEP_BACKUPS", { skip: process.platform !== "win32" }, () => {
  const runWithEnv = (name, envOverrides) => {
    const home = path.join(root, name, "home");
    const releases = path.join(root, name, "releases");
    const env = { ...process.env, ...envOverrides };
    if (envOverrides.HARNESS_DEPLOY_KEEP_BACKUPS === undefined) delete env.HARNESS_DEPLOY_KEEP_BACKUPS;
    const p = spawnSync(
      "powershell.exe",
      [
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
        home,
        "-ReleaseRoot",
        releases,
        "-LanAddress",
        "none",
        "-DryRun",
      ],
      { cwd: repo, env, encoding: "utf8", timeout: 30000, windowsHide: true },
    );
    assert.ifError(p.error);
    return { p, output: p.stdout + p.stderr };
  };
  const def = runWithEnv("keep-default", { HARNESS_DEPLOY_KEEP_BACKUPS: undefined });
  assert.equal(def.p.status, 0, def.output);
  assert.match(def.output, /Keep=1;/);

  const custom = runWithEnv("keep-custom", { HARNESS_DEPLOY_KEEP_BACKUPS: "3" });
  assert.equal(custom.p.status, 0, custom.output);
  assert.match(custom.output, /Keep=3;/);

  const invalid = runWithEnv("keep-invalid", { HARNESS_DEPLOY_KEEP_BACKUPS: "0" });
  assert.notEqual(invalid.p.status, 0);
  assert.match(invalid.output, /Invalid HARNESS_DEPLOY_KEEP_BACKUPS/);
});

test("AssertBackupDiskSpace aborts with bilingual error when free space is insufficient", {
  skip: process.platform !== "win32",
}, () => {
  const home = mkdtempSync(path.join(tmpdir(), "harness-space-"));
  try {
    mkdirSync(path.join(home, "data"), { recursive: true });
    // Only the database counts; attachments/blobs and config are not backed up.
    writeFileSync(path.join(home, "data", "database.sqlite"), Buffer.alloc(100 * 1024, 1));
    writeFileSync(path.join(home, "data", "blob.bin"), Buffer.alloc(4 * 1024 * 1024, 1));
    writeFileSync(path.join(home, "config.json"), Buffer.alloc(1024, 2));
    const quote = (s) => "'" + s.replaceAll("'", "''") + "'";
    const loadFns =
      "$ast=[Management.Automation.Language.Parser]::ParseFile(" +
      quote(script) +
      ",[ref]$null,[ref]$null);" +
      "foreach($name in @('FormatByteSize','GetDirectorySizeBytes','AssertBackupDiskSpace')){" +
      "$fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true);" +
      "Invoke-Expression $fn.Extent.Text};function Log($m){};";

    const backupRoot = path.join(home, "custom-backups");
    const failCmd =
      "[Console]::OutputEncoding=[Text.Encoding]::UTF8; " +
      loadFns +
      " try { AssertBackupDiskSpace " +
      quote(home) +
      " " +
      quote(backupRoot) +
      " " +
      100 * 1024 +
      "; exit 0 } catch { Write-Output $_.Exception.Message; exit 1 }";
    const failRun = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(failCmd, "utf16le").toString("base64")],
      { encoding: "utf8", windowsHide: true },
    );
    assert.equal(failRun.status, 1, failRun.stdout + failRun.stderr);
    const errOut = failRun.stdout + failRun.stderr;
    assert.match(errOut, /Insufficient disk space/);
    assert.match(errOut, /available 100\.00 KB/);
    assert.match(errOut, /custom-backups/);
    assert.match(errOut, /可用空间不足/);
    assert.match(errOut, /required .*1\.2/);

    const okCmd =
      loadFns +
      " AssertBackupDiskSpace " +
      quote(home) +
      " " +
      quote(backupRoot) +
      " " +
      200 * 1024 +
      "; Write-Output 'SPACE_OK'";
    const okRun = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(okCmd, "utf16le").toString("base64")],
      { encoding: "utf8", windowsHide: true },
    );
    assert.equal(okRun.status, 0, okRun.stdout + okRun.stderr);
    assert.match(okRun.stdout, /SPACE_OK/);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("CopySnapshot failure cleans up incomplete backup directory before stop", {
  skip: process.platform !== "win32",
}, () => {
  const home = mkdtempSync(path.join(tmpdir(), "harness-cleanup-"));
  try {
    const source = readFileSync(script, "utf8");
    const blockStart = source.indexOf("    if ($BackupNeeded) {");
    const blockEnd = source.indexOf("    $Stopped = $true");
    assert.ok(blockStart >= 0 && blockEnd > blockStart);
    const backupBlock = source.slice(blockStart, blockEnd);
    const quote = (s) => "'" + s.replaceAll("'", "''") + "'";
    const code =
      "$ErrorActionPreference='Stop';" +
      "$HarnessHome=" +
      quote(home) +
      "; $BackupRoot=" +
      quote(home) +
      "; $Stamp='20261202T000000000'; $Hash='abcdef0123456789'; $RunId='test';" +
      "$Target=[pscustomobject]@{}; $Previous=$null; $Port=18899; $Backup=$null; $Stopped=$false; $BackupNeeded=$true;" +
      "function Log($m){ Write-Output $m };" +
      "function AssertBackupDiskSpace($h,$b){};" +
      "function JsonWrite($p,$o){};" +
      "function CopySnapshot([string]$Destination){" +
      "  New-Item -ItemType Directory -Path $Destination -Force | Out-Null;" +
      "  [IO.File]::WriteAllText((Join-Path $Destination 'partial.tmp'), 'half');" +
      "  throw 'simulated ENOSPC';" +
      "};" +
      "try {\n" +
      backupBlock +
      "\n  throw 'expected failure';" +
      "} catch {" +
      "  if ($_.Exception.Message -ne 'simulated ENOSPC') { throw };" +
      "  if ($null -ne $Backup) { throw 'Backup should be cleared' };" +
      "  if ($Stopped) { throw 'Should fail before stop' };" +
      "  Write-Output 'CLEANUP_OK';" +
      "}";
    const runCleanup = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
      { encoding: "utf8", windowsHide: true },
    );
    assert.equal(runCleanup.status, 0, runCleanup.stdout + runCleanup.stderr);
    assert.match(runCleanup.stdout, /Cleaned up incomplete backup directory/);
    assert.match(runCleanup.stdout, /CLEANUP_OK/);
    assert.deepEqual(readdirSync(home), []);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("HARNESS_DEPLOY_BACKUP_ROOT defaults to backups under HarnessHome, creates missing dir, and falls back with warning on unavailable drive", {
  skip: process.platform !== "win32",
}, () => {
  const tmp = mkdtempSync(path.join(tmpdir(), "harness-broot-"));
  try {
    const home = path.join(tmp, "home");
    mkdirSync(home, { recursive: true });
    const configured = path.join(tmp, "new-backup-root");
    const quote = (s) => "'" + s.replaceAll("'", "''") + "'";
    const loadFn =
      "$ast=[Management.Automation.Language.Parser]::ParseFile(" +
      quote(script) +
      ",[ref]$null,[ref]$null);" +
      "$fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'ResolveBackupRoot'},$true);" +
      "Invoke-Expression $fn.Extent.Text; function Log($m){ Write-Host $m };";

    const createCmd =
      loadFn +
      " $r = ResolveBackupRoot " +
      quote(home) +
      " " +
      quote(configured) +
      " -CreateIfMissing; Write-Output ('ROOT=' + $r)";
    const createRun = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(createCmd, "utf16le").toString("base64")],
      { encoding: "utf8", windowsHide: true },
    );
    assert.equal(createRun.status, 0, createRun.stdout + createRun.stderr);
    assert.match(createRun.stdout, new RegExp("ROOT=" + configured.replaceAll("\\", "\\\\")));
    assert.equal(existsSync(configured), true);

    const fallbackCmd =
      loadFn +
      " $r = ResolveBackupRoot " +
      quote(home) +
      " 'Q:\\nonexistent-harness-backups' -CreateIfMissing; Write-Output ('ROOT=' + $r)";
    const fallbackRun = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(fallbackCmd, "utf16le").toString("base64")],
      { encoding: "utf8", windowsHide: true },
    );
    assert.equal(fallbackRun.status, 0, fallbackRun.stdout + fallbackRun.stderr);
    assert.match(fallbackRun.stdout, /WARNING:.*falling back/);
    assert.match(fallbackRun.stdout, new RegExp("ROOT=" + home.replaceAll("\\", "\\\\")));

    const dryEnv = { ...process.env };
    delete dryEnv.HARNESS_DEPLOY_BACKUP_ROOT;
    delete dryEnv.HARNESS_RELEASE_ROOT;
    const dryRun = spawnSync(
      "powershell.exe",
      [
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
        path.join(tmp, "dry-home"),
        "-LanAddress",
        "none",
        "-DryRun",
      ],
      { cwd: repo, env: dryEnv, encoding: "utf8", timeout: 30000, windowsHide: true },
    );
    assert.equal(dryRun.status, 0, dryRun.stdout + dryRun.stderr);
    assert.ok(
      (dryRun.stdout + dryRun.stderr).includes("backup root=" + path.join(tmp, "dry-home", "backups")),
      dryRun.stdout + dryRun.stderr,
    );
    assert.ok(dryRun.stdout.includes("release root=" + path.join(tmp, "dry-home", "releases")), dryRun.stdout);
    assert.equal(existsSync(path.join(tmp, "dry-home")), false);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("retention prunes both BackupRoot and legacy HarnessHome without moving old backups", {
  skip: process.platform !== "win32",
}, () => {
  const tmp = mkdtempSync(path.join(tmpdir(), "harness-ret-split-"));
  try {
    const legacyHome = path.join(tmp, "home");
    const backupRoot = path.join(tmp, "backups");
    const releases = path.join(tmp, "releases");
    mkdirSync(legacyHome, { recursive: true });
    mkdirSync(backupRoot, { recursive: true });
    mkdirSync(releases, { recursive: true });
    const name = (day, port) =>
      "backup-pre-202611" + day + "T000000000-abcdefabcdef-202611" + day + "T000000000-" + port + "-0123abcd";
    for (const d of [name("01", 8787), name("02", 8787), name("03", 8787), "backup-pre-manual"]) {
      mkdirSync(path.join(legacyHome, d, "pre-stop"), { recursive: true });
    }
    for (const d of [name("04", 8787), name("05", 8787), name("06", 8787), name("01", 18900)]) {
      mkdirSync(path.join(backupRoot, d, "pre-stop"), { recursive: true });
    }
    const quote = (s) => "'" + s.replaceAll("'", "''") + "'";
    const cmd =
      "$ast=[Management.Automation.Language.Parser]::ParseFile(" +
      quote(script) +
      ",[ref]$null,[ref]$null);" +
      "$fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Retention'},$true);" +
      "function Log($m){}; Invoke-Expression $fn.Extent.Text; $HarnessHome=" +
      quote(legacyHome) +
      "; $BackupRoot=" +
      quote(backupRoot) +
      "; $ReleaseRoot=" +
      quote(releases) +
      "; $Port=8787; $Keep=2; Retention";
    const runRet = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(cmd, "utf16le").toString("base64")],
      { encoding: "utf8", windowsHide: true },
    );
    assert.equal(runRet.status, 0, runRet.stdout + runRet.stderr);
    assert.deepEqual(readdirSync(legacyHome).sort(), [name("02", 8787), name("03", 8787), "backup-pre-manual"].sort());
    assert.deepEqual(readdirSync(backupRoot).sort(), [name("01", 18900), name("05", 8787), name("06", 8787)].sort());
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

// node puts its children in a job object, so on Windows these take the rerun-outside-the-job path.
const spaced = (name) => path.join(root, name + " with space", "home");
const detachedLogs = (home, ext) =>
  readdirSync(path.join(home, "logs")).filter((n) => n.startsWith("detached-") && n.endsWith(ext));

test("A cold deploy leaves the caller job and keeps env, output and exit code", {
  skip: process.platform !== "win32",
}, () => {
  const home = spaced("detached-deploy");
  const p = spawnSync(
    "powershell.exe",
    [
      "-NoProfile",
      "-NonInteractive",
      "-ExecutionPolicy",
      "Bypass",
      "-File",
      script,
      "0000000",
      "-Port",
      "18899",
      "-HarnessHome",
      home,
      "-ReleaseRoot",
      path.join(root, "detached-releases"),
      "-LanAddress",
      "none",
    ],
    {
      cwd: repo,
      encoding: "utf8",
      timeout: 60000,
      windowsHide: true,
      env: { ...process.env, HARNESS_DEPLOY_KEEP_BACKUPS: "0" },
    },
  );
  assert.ifError(p.error);
  assert.equal(p.status, 1, p.stdout + p.stderr);
  assert.match(p.stdout, /Running outside the caller's job object/);
  assert.match(p.stderr, /Invalid HARNESS_DEPLOY_KEEP_BACKUPS/);
  assert.equal(detachedLogs(home, ".out").length, 1);
});

test("harness-service start leaves the caller job and reports the rerun failure", {
  skip: process.platform !== "win32",
}, () => {
  const home = spaced("detached-service");
  const p = spawnSync(
    "powershell.exe",
    [
      "-NoProfile",
      "-NonInteractive",
      "-ExecutionPolicy",
      "Bypass",
      "-File",
      path.join(repo, "scripts/harness-service.ps1"),
      "start",
      "-Port",
      "18899",
      "-HarnessHome",
      home,
    ],
    { cwd: repo, encoding: "utf8", timeout: 60000, windowsHide: true },
  );
  assert.ifError(p.error);
  assert.equal(p.status, 1, p.stdout + p.stderr);
  assert.match(p.stdout, /Running outside the caller's job object/);
  assert.match(p.stderr, /deploy-state-18899\.json/);
  assert.equal(detachedLogs(home, ".err").length, 1);
});
