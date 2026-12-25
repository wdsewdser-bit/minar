// Runs deploy.ps1, or functions of it, in temporary homes. Never uses the real .harness.
import assert from "node:assert/strict";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  functionsOf,
  headCommit,
  powerShellOutput,
  quote,
  runPowerShell,
  runScript,
  scripts,
  windowsOnly,
} from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const source = readFileSync(path.join(scripts, "deploy.ps1"), "utf8");
const root = tempDir("deploy");
/** Without the settings of a developer, which name the folders of the real installation. */
const environment = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith("HARNESS_")));

async function deploy(name, args, { env = {}, target = headCommit() } = {}) {
  const home = path.join(root, name, "home");
  const releases = path.join(root, name, "releases");
  const folders = ["-HarnessHome", home, "-ReleaseRoot", releases];
  const result = await runScript("deploy.ps1", [target, "-Port", "18899", "-LanAddress", "none", ...folders, ...args], {
    env: { ...environment, ...env },
  });
  return { ...result, home, releases };
}

test("DryRun plans deployment without creating even its home/release directories", windowsOnly, async () => {
  const run = await deploy("dry", ["-DryRun"]);
  assert.equal(run.status, 0, run.out);
  assert.match(run.out, /DRY RUN/);
  assert.match(run.out, /DRY RUN CLI:.*harness.exe/);
  assert.match(run.out, /USER Path only/);
  assert.match(
    run.out,
    /wait for idle -> database-only online SQLite snapshot, only if the target has unapplied migrations .* -> recheck idle -> verify\/stop owner -> start hidden/,
  );
  assert.match(run.out, /healthz\/session\.list\/decision\.get\/cache\.keepalive\.get smoke/);
  assert.equal(existsSync(run.home), false);
  assert.equal(existsSync(run.releases), false);
});

test("Force with DryRun still neither creates files nor attempts a stop", windowsOnly, async () => {
  const run = await deploy("dry-force", ["-DryRun", "-Force", "-IdleWaitSeconds", "0"]);
  assert.equal(run.status, 0, run.out);
  assert.match(run.out, /DRY RUN: no directories, locks, builds, backups, history writes, process starts or stops/);
  assert.equal(existsSync(run.home), false);
  assert.equal(existsSync(run.releases), false);
});

test("Rollback without prior state fails unattended and does not create directories", windowsOnly, async () => {
  const run = await deploy("no-previous", ["-Rollback", "-DryRun"]);
  assert.equal(run.status, 1, run.out);
  assert.match(run.out, /No previous release/);
  assert.equal(existsSync(run.home), false);
});

/** Writes the state file of an earlier deployment and returns a check that nothing changed it. */
function priorState(name, state) {
  const home = path.join(root, name, "home");
  mkdirSync(home, { recursive: true });
  const file = path.join(home, "deploy-state-18899.json");
  const text = JSON.stringify(state);
  writeFileSync(file, text);
  return () => {
    assert.equal(readFileSync(file, "utf8"), text);
    assert.equal(existsSync(path.join(home, "deploy-history.jsonl")), false);
  };
}

test("Rollback requires the expected previous commit, even in DryRun", windowsOnly, async () => {
  const unchanged = priorState("mismatch", { current: { commit: headCommit() }, previous: { commit: "0".repeat(40) } });
  const run = await deploy("mismatch", ["-Rollback", "-DryRun"]);
  assert.equal(run.status, 1, run.out);
  assert.match(run.out, /Rollback target mismatch/);
  unchanged();
});

test("Rollback DryRun also plans CLI/PATH repointing without modifying state or user PATH", windowsOnly, async () => {
  const exe = path.join(root, "rollback-plan", "old-release", "harness.exe");
  const unchanged = priorState("rollback-plan", {
    current: { commit: "1".repeat(40) },
    previous: { commit: headCommit(), exe, release: path.dirname(exe) },
  });
  const run = await deploy("rollback-plan", ["-Rollback", "-DryRun"]);
  assert.equal(run.status, 0, run.out);
  assert.match(run.out, /Rollback target=/);
  assert.ok(run.out.includes(exe));
  assert.match(run.out, /DRY RUN CLI:/);
  unchanged();
});

test("Missing mandatory commit exits without an interactive prompt", windowsOnly, async () => {
  const run = await runScript("deploy.ps1", [], { env: environment });
  assert.notEqual(run.status, 0);
  assert.match(run.stderr, /Commit|NonInteractive/);
});

test("Incomplete release is preserved and fails before any stop or backup", windowsOnly, async () => {
  const release = path.join(root, "incomplete", "releases", headCommit().slice(0, 12));
  mkdirSync(release, { recursive: true });
  const sentinel = path.join(release, "DO-NOT-DELETE.txt");
  writeFileSync(sentinel, "preserve");
  const run = await deploy("incomplete", []);
  assert.equal(run.status, 1, run.out);
  assert.match(run.out, /Incomplete release retained/);
  assert.equal(readFileSync(sentinel, "utf8"), "preserve");
  const rows = readFileSync(path.join(run.home, "deploy-history.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
  assert.equal(rows.length, 1);
  assert.equal(rows[0].result, "failed");
  assert.equal(rows[0].backup, null);
});

test(
  "Atomic state replacement works on Windows PowerShell 5.1 and retains the previous state",
  windowsOnly,
  async () => {
    const target = path.join(root, "state-atomic.json");
    await powerShellOutput(`
    ${functionsOf("deploy.ps1", ["JsonWrite"])}
    $RunId = 'test'; $Utf8 = [Text.UTF8Encoding]::new($false)
    JsonWrite ${quote(target)} @{value = 1}
    JsonWrite ${quote(target)} @{value = 2}
  `);
    assert.equal(JSON.parse(readFileSync(target, "utf8")).value, 2);
    const backups = readdirSync(root).filter((f) => f.startsWith("state-atomic.json.") && f.endsWith(".previous"));
    assert.equal(backups.length, 1);
    assert.equal(JSON.parse(readFileSync(path.join(root, backups[0]), "utf8")).value, 1);
  },
);

test(
  "CLI install stages binary, renames old file, and modifies only mocked user PATH without duplicates",
  windowsOnly,
  async () => {
    const bin = path.join(root, "cli-install", "bin");
    mkdirSync(bin, { recursive: true });
    const exe = path.join(root, "cli-install", "release.exe");
    writeFileSync(exe, "new executable");
    writeFileSync(path.join(bin, "harness.exe"), "old locked executable placeholder");
    await powerShellOutput(`
    ${functionsOf("deploy.ps1", ["InstallCli"])}
    $DryRun = $false; $SkipCliInstall = $false; $RunId = 'test'; $script:user = 'existing-user-dir'; $script:sets = 0
    function Log($m) {}
    function GetUserPath { return $script:user }
    function SetUserPath($v) { $script:user = $v; $script:sets++ }
    $release = [pscustomobject]@{exe = ${quote(exe)}}
    InstallCli $release ${quote(bin)}
    InstallCli $release ${quote(bin)}
    if ($script:sets -ne 1) { throw 'duplicate PATH update' }
    if ($script:user -ne ${quote("existing-user-dir;" + bin)}) { throw 'wrong user PATH' }
  `);
    assert.equal(readFileSync(path.join(bin, "harness.exe"), "utf8"), "new executable");
    assert.ok(readdirSync(bin).some((f) => f.endsWith(".previous")));
    assert.match(source, /Smoke \$NewProcess \$Target\s+InstallCli \$Target/);
    // Recovery must stop and rethrow if its smoke fails, before repointing the CLI.
    assert.match(
      source,
      /Smoke \$restored \$Previous\s*\}\s*catch\s*\{\s*StopOwned \$restored\s+throw\s*\}\s*InstallCli \$Previous/,
    );
  },
);

for (const [name, listeners, expected] of [
  ["Port with multiple owners is refused before process inspection", "@(101, 102)", /multiple owners/],
  ["A non-Harness owner is never adopted or stopped", "@(101)", /not an inspectable harness\.exe/],
])
  test(name, windowsOnly, async () => {
    const run = await runPowerShell(`
      ${functionsOf("deploy.ps1", ["InspectCurrent"])}
      $Port = 18899
      function Get-HarnessListenerIds { ${listeners} }
      function Get-CimInstance($ClassName, $Filter) {
        if (${listeners}.Count -ne 1) { throw 'must not inspect' }
        [pscustomobject]@{Name = 'node.exe'; ProcessId = 101}
      }
      InspectCurrent $null
    `);
    assert.equal(run.status, 1, run.out);
    assert.match(run.stderr, expected);
  });

const backupName = (day, port) =>
  `backup-pre-202611${day}T000000000-abcdefabcdef-202611${day}T000000000-${port}-0123abcd`;

test("retention deletes only older deploy backups of the same port", windowsOnly, async () => {
  const home = tempDir("retention");
  const releases = path.join(home, "releases");
  mkdirSync(releases);
  const all = [
    backupName("01", 8787),
    backupName("02", 8787),
    backupName("03", 8787),
    backupName("01", 18900),
    "backup-pre-manual",
  ];
  for (const dir of all) mkdirSync(path.join(home, dir, "pre-stop"), { recursive: true });
  await powerShellOutput(`
    ${functionsOf("deploy.ps1", ["Retention"])}
    function Log($m) {}
    $HarnessHome = ${quote(home)}; $BackupRoot = $HarnessHome; $ReleaseRoot = ${quote(releases)}; $Port = 8787; $Keep = 2
    Retention
  `);
  assert.deepEqual(readdirSync(home).sort(), [...all.slice(1), "releases"].sort());
});

test("retention prunes both BackupRoot and legacy HarnessHome without moving old backups", windowsOnly, async () => {
  const folder = tempDir("retention split");
  const legacyHome = path.join(folder, "home");
  const backupRoot = path.join(folder, "backups");
  const releases = path.join(folder, "releases");
  mkdirSync(releases);
  for (const name of [backupName("01", 8787), backupName("02", 8787), backupName("03", 8787), "backup-pre-manual"])
    mkdirSync(path.join(legacyHome, name, "pre-stop"), { recursive: true });
  for (const name of [backupName("04", 8787), backupName("05", 8787), backupName("06", 8787), backupName("01", 18900)])
    mkdirSync(path.join(backupRoot, name, "pre-stop"), { recursive: true });
  await powerShellOutput(`
    ${functionsOf("deploy.ps1", ["Retention"])}
    function Log($m) {}
    $HarnessHome = ${quote(legacyHome)}; $BackupRoot = ${quote(backupRoot)}; $ReleaseRoot = ${quote(releases)}
    $Port = 8787; $Keep = 2
    Retention
  `);
  assert.deepEqual(
    readdirSync(legacyHome).sort(),
    [backupName("02", 8787), backupName("03", 8787), "backup-pre-manual"].sort(),
  );
  assert.deepEqual(
    readdirSync(backupRoot).sort(),
    [backupName("01", 18900), backupName("05", 8787), backupName("06", 8787)].sort(),
  );
});

test("Keep defaults to 1 and honors HARNESS_DEPLOY_KEEP_BACKUPS", windowsOnly, async () => {
  const standard = await deploy("keep-default", ["-DryRun"]);
  assert.equal(standard.status, 0, standard.out);
  assert.match(standard.out, /Keep=1;/);

  const custom = await deploy("keep-custom", ["-DryRun"], { env: { HARNESS_DEPLOY_KEEP_BACKUPS: "3" } });
  assert.equal(custom.status, 0, custom.out);
  assert.match(custom.out, /Keep=3;/);

  const invalid = await deploy("keep-invalid", ["-DryRun"], { env: { HARNESS_DEPLOY_KEEP_BACKUPS: "0" } });
  assert.notEqual(invalid.status, 0);
  assert.match(invalid.out, /Invalid HARNESS_DEPLOY_KEEP_BACKUPS/);
});

test("AssertBackupDiskSpace aborts with bilingual error when free space is insufficient", windowsOnly, async () => {
  const home = tempDir("space");
  mkdirSync(path.join(home, "data"));
  // Only the database counts; attachments/blobs and config are not backed up.
  writeFileSync(path.join(home, "data", "database.sqlite"), Buffer.alloc(100 * 1024, 1));
  writeFileSync(path.join(home, "data", "blob.bin"), Buffer.alloc(4 * 1024 * 1024, 1));
  writeFileSync(path.join(home, "config.json"), Buffer.alloc(1024, 2));
  const backupRoot = path.join(home, "custom-backups");
  const withFreeSpace = (kilobytes) =>
    runPowerShell(`
      [Console]::OutputEncoding = [Text.Encoding]::UTF8
      ${functionsOf("deploy.ps1", ["FormatByteSize", "AssertBackupDiskSpace"])}
      function Log($m) {}
      AssertBackupDiskSpace ${quote(home)} ${quote(backupRoot)} ${kilobytes * 1024}
      'SPACE_OK'
    `);
  const refused = await withFreeSpace(100);
  assert.equal(refused.status, 1, refused.out);
  assert.match(refused.out, /Insufficient disk space/);
  assert.match(refused.out, /available 100\.00 KB/);
  assert.match(refused.out, /custom-backups/);
  assert.match(refused.out, /可用空间不足/);
  assert.match(refused.out, /required .*1\.2/);
  const accepted = await withFreeSpace(200);
  assert.equal(accepted.status, 0, accepted.out);
  assert.match(accepted.stdout, /SPACE_OK/);
});

test("CopySnapshot failure cleans up incomplete backup directory before stop", windowsOnly, async () => {
  const home = tempDir("cleanup");
  const blockStart = source.indexOf("    if ($BackupNeeded) {");
  const blockEnd = source.indexOf("    $Stopped = $true");
  assert.ok(blockStart >= 0 && blockEnd > blockStart);
  const out = await powerShellOutput(`
    $HarnessHome = ${quote(home)}; $BackupRoot = ${quote(home)}
    $Stamp = '20261202T000000000'; $Hash = 'abcdef0123456789'; $RunId = 'test'; $Port = 18899
    $Target = [pscustomobject]@{}; $Previous = $null; $Backup = $null; $Stopped = $false; $BackupNeeded = $true
    function Log($m) { Write-Output $m }
    function AssertBackupDiskSpace($h, $b) {}
    function JsonWrite($p, $o) {}
    function CopySnapshot([string]$Destination) {
      New-Item -ItemType Directory -Path $Destination -Force | Out-Null
      [IO.File]::WriteAllText((Join-Path $Destination 'partial.tmp'), 'half')
      throw 'simulated ENOSPC'
    }
    try {
      ${source.slice(blockStart, blockEnd)}
      throw 'expected failure'
    } catch {
      if ($_.Exception.Message -ne 'simulated ENOSPC') { throw }
      if ($null -ne $Backup) { throw 'Backup should be cleared' }
      if ($Stopped) { throw 'Should fail before stop' }
      'CLEANUP_OK'
    }
  `);
  assert.match(out, /Cleaned up incomplete backup directory/);
  assert.match(out, /CLEANUP_OK/);
  assert.deepEqual(readdirSync(home), []);
});

test(
  "the backup root is created on demand and falls back with a warning on an unavailable drive",
  windowsOnly,
  async () => {
    const folder = tempDir("backup root");
    const home = path.join(folder, "home");
    mkdirSync(home);
    const resolve = (configured) =>
      powerShellOutput(`
      ${functionsOf("deploy.ps1", ["ResolveBackupRoot"])}
      function Log($m) { Write-Host $m }
      'ROOT=' + (ResolveBackupRoot ${quote(home)} ${quote(configured)} -CreateIfMissing)
    `);
    const configured = path.join(folder, "new-backup-root");
    const created = await resolve(configured);
    assert.ok(created.includes("ROOT=" + configured), created);
    assert.equal(existsSync(configured), true);

    const fallback = await resolve("Q:\\nonexistent-harness-backups");
    assert.match(fallback, /WARNING:.*falling back/);
    assert.ok(fallback.includes("ROOT=" + home), fallback);
  },
);

test("without settings, backups and releases go below the home directory", windowsOnly, async () => {
  const home = path.join(root, "defaults", "home");
  const run = await runScript(
    "deploy.ps1",
    [headCommit(), "-Port", "18899", "-HarnessHome", home, "-LanAddress", "none", "-DryRun"],
    { env: environment },
  );
  assert.equal(run.status, 0, run.out);
  assert.ok(run.out.includes("backup root=" + path.join(home, "backups")), run.out);
  assert.ok(run.out.includes("release root=" + path.join(home, "releases")), run.out);
  assert.equal(existsSync(home), false);
});

// Node.js puts its children in a job object, so on Windows these take the rerun-outside-the-job path.
const detachedLogs = (home, ext) =>
  readdirSync(path.join(home, "logs")).filter((n) => n.startsWith("detached-") && n.endsWith(ext));

test("A cold deploy leaves the caller job and keeps env, output and exit code", windowsOnly, async () => {
  const run = await deploy("detached deploy", [], { target: "0000000", env: { HARNESS_DEPLOY_KEEP_BACKUPS: "0" } });
  assert.equal(run.status, 1, run.out);
  assert.match(run.stdout, /Running outside the caller's job object/);
  assert.match(run.stderr, /Invalid HARNESS_DEPLOY_KEEP_BACKUPS/);
  assert.equal(detachedLogs(run.home, ".out").length, 1);
});

test("harness-service start leaves the caller job and reports the rerun failure", windowsOnly, async () => {
  const home = path.join(root, "detached service", "home");
  const run = await runScript("harness-service.ps1", ["start", "-Port", "18899", "-HarnessHome", home], {
    env: environment,
  });
  assert.equal(run.status, 1, run.out);
  assert.match(run.stdout, /Running outside the caller's job object/);
  assert.match(run.stderr, /deploy-state-18899\.json/);
  assert.equal(detachedLogs(home, ".err").length, 1);
});
