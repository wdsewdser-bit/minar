// The real deploy.ps1 on temporary folders, and single functions of it with mocks. Nothing is built, stopped or installed.
import assert from "node:assert/strict";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { describe, test } from "node:test";
import { functionsOf, headCommit, powerShellOutput, quote, runScript, scripts } from "./test/powershell.mjs";
import { freePort, tempFolder } from "./test/resources.mjs";

const source = readFileSync(path.join(scripts, "deploy.ps1"), "utf8");
const commit = headCommit();
// What the user has set must not decide a test.
const noSettings = {
  HARNESS_DEPLOY_BACKUP_ROOT: undefined,
  HARNESS_DEPLOY_KEEP_BACKUPS: undefined,
  HARNESS_RELEASE_ROOT: undefined,
};

async function instance() {
  const root = tempFolder("harness deploy test-");
  const home = path.join(root, "home");
  const port = await freePort();
  return {
    root,
    home,
    port,
    state: path.join(home, `deploy-state-${port}.json`),
    run: (args = [], env = {}) =>
      runScript("deploy.ps1", [commit, "-Port", `${port}`, "-HarnessHome", home, "-LanAddress", "none", ...args], {
        env: { ...noSettings, ...env },
      }),
  };
}

describe("deploy.ps1", { concurrency: true, skip: process.platform !== "win32" }, () => {
  for (const { name, args = [], env, status = 0, shows } of [
    {
      name: "a dry run prints the plan",
      shows: [
        /DRY RUN CLI:.*harness.exe/,
        /USER Path only/,
        /wait for idle -> database-only online SQLite snapshot, only if the target has unapplied migrations .* -> recheck idle -> verify\/stop owner -> start hidden/,
        /healthz\/session\.list\/decision\.get\/cache\.keepalive\.get smoke/,
        /backup root=.*home\\backups; release root=.*home\\releases/,
        /Keep=1;/,
      ],
    },
    {
      name: "a forced dry run stops nothing either, and shows the settings of the user",
      args: ["-Force", "-IdleWaitSeconds", "0"],
      env: { HARNESS_DEPLOY_KEEP_BACKUPS: "3", HARNESS_RELEASE_ROOT: "D:\\other releases" },
      shows: [
        /DRY RUN: no directories, locks, builds, backups, history writes, process starts or stops/,
        /release root=D:\\other releases/,
        /Keep=3;/,
      ],
    },
    {
      name: "a number of backups that makes no sense is refused",
      env: { HARNESS_DEPLOY_KEEP_BACKUPS: "0" },
      status: 1,
      shows: [/Invalid HARNESS_DEPLOY_KEEP_BACKUPS/],
    },
    {
      name: "without a release before there is no rollback",
      args: ["-Rollback"],
      status: 1,
      shows: [/No previous release/],
    },
  ])
    test(`${name}; no folder is made`, async () => {
      const { home, run } = await instance();
      const result = await run(["-DryRun", ...args], env);
      assert.equal(result.status, status, result.out);
      for (const text of shows) assert.match(result.out, text);
      assert.equal(existsSync(home), false);
    });

  const exe = "D:\\old release\\harness.exe";
  for (const [name, state, status, shows] of [
    [
      "a rollback to any other release than the one before is refused",
      { current: { commit }, previous: { commit: "0".repeat(40) } },
      1,
      ["Rollback target mismatch"],
    ],
    [
      "the dry run of a rollback also shows what becomes of the CLI",
      { current: { commit: "1".repeat(40) }, previous: { commit, exe, release: path.dirname(exe) } },
      0,
      ["Rollback target=", `DRY RUN CLI: copy ${exe}`],
    ],
  ])
    test(`${name}; nothing is written`, async () => {
      const deployed = await instance();
      mkdirSync(deployed.home);
      writeFileSync(deployed.state, JSON.stringify(state));
      const result = await deployed.run(["-Rollback", "-DryRun"]);
      assert.equal(result.status, status, result.out);
      for (const text of shows) assert.ok(result.out.includes(text), result.out);
      assert.deepEqual(readdirSync(deployed.home), [path.basename(deployed.state)]);
      assert.deepEqual(JSON.parse(readFileSync(deployed.state, "utf8")), state);
    });

  test("a missing commit is an error, not a question", async () => {
    const result = await runScript("deploy.ps1");
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /Commit|NonInteractive/);
  });

  // Node puts its children in a job object, so both scripts take the way out of it.
  const assertLeftJob = (home, result) => {
    assert.equal(result.status, 1, result.out);
    assert.match(result.stdout, /Running outside the caller's job object/);
    const logs = readdirSync(path.join(home, "logs")).filter((name) => name.startsWith("detached-"));
    assert.deepEqual(logs.map(path.extname).sort(), [".err", ".out"]);
  };

  test("a cold deploy leaves the job object with its settings, and keeps a release that is not complete", async () => {
    const { home, root, run } = await instance();
    const releases = path.join(root, "releases");
    const release = path.join(releases, commit.slice(0, 12));
    mkdirSync(release, { recursive: true });
    writeFileSync(path.join(release, "file"), "of an earlier try");
    const result = await run([], { HARNESS_RELEASE_ROOT: releases });
    assertLeftJob(home, result);
    assert.match(result.stdout, /Incomplete release retained/);
    assert.deepEqual(readdirSync(release), ["file"]);
    const history = readFileSync(path.join(home, "deploy-history.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
    assert.deepEqual(
      history.map((row) => [row.result, row.backup]),
      [["failed", null]],
    );
  });

  test("the start of the service leaves the job object and passes on why it failed", async () => {
    const { home, port, state } = await instance();
    const result = await runScript("harness-service.ps1", ["start", "-Port", `${port}`, "-HarnessHome", home]);
    assertLeftJob(home, result);
    assert.ok(result.stderr.includes(path.basename(state)), result.stderr);
  });

  test("a state file is replaced in one step, and the one before is kept", async () => {
    const root = tempFolder("harness deploy test-");
    const file = quote(path.join(root, "state.json"));
    await powerShellOutput(`${functionsOf("deploy.ps1", ["JsonWrite"])}
$RunId = 'test'; $Utf8 = New-Object Text.UTF8Encoding($false)
JsonWrite ${file} @{value = 1}
JsonWrite ${file} @{value = 2}`);
    const [now, before, ...others] = readdirSync(root).sort();
    assert.equal(now, "state.json");
    assert.match(before, /^state\.json\..+\.previous$/);
    assert.deepEqual(others, []);
    const values = [now, before].map((name) => JSON.parse(readFileSync(path.join(root, name), "utf8")).value);
    assert.deepEqual(values, [2, 1]);
  });

  test("the CLI is installed next to the old one, and its folder goes on the PATH of the user once", async () => {
    const root = tempFolder("harness deploy test-");
    const bin = path.join(root, "bin");
    const release = path.join(root, "release.exe");
    mkdirSync(bin);
    writeFileSync(release, "new");
    writeFileSync(path.join(bin, "harness.exe"), "old, in use");
    const out = await powerShellOutput(`${functionsOf("deploy.ps1", ["InstallCli"])}
$DryRun = $false; $SkipCliInstall = $false; $RunId = 'test'
$userPath = 'folder of the user'; $changes = 0
function Log($Message) {}
function GetUserPath { $userPath }
function SetUserPath($Value) { $script:userPath = $Value; $script:changes++ }
foreach ($time in 1..2) { InstallCli ([pscustomobject]@{exe = ${quote(release)}}) ${quote(bin)} }
"$changes $userPath"`);
    assert.equal(out.trim(), `1 folder of the user;${bin}`);
    const [now, ...before] = readdirSync(bin).sort();
    assert.equal(readFileSync(path.join(bin, now), "utf8"), "new");
    assert.deepEqual(before.map((name) => readFileSync(path.join(bin, name), "utf8")).sort(), ["new", "old, in use"]);
  });

  test("the CLI follows a release only after its smoke test, also when the release before is restored", () => {
    assert.match(source, /Smoke \$NewProcess \$Target\s+InstallCli \$Target/);
    assert.match(
      source,
      /Smoke \$restored \$Previous\s*\}\s*catch\s*\{\s*StopOwned \$restored\s+throw\s*\}\s*InstallCli \$Previous/,
    );
  });

  test("a port with several owners, or with one that is not ours, is refused", async () => {
    const out = await powerShellOutput(`${functionsOf("deploy.ps1", ["InspectCurrent"])}
$Port = 18899
function Get-HarnessListenerIds { $owners }
function Get-CimInstance {
  if ($owners.Count -ne 1) { throw 'looked at a process' }
  [pscustomobject]@{Name = 'node.exe'; ProcessId = 101}
}
$owners = 101, 102
try { InspectCurrent $null } catch { $_.Exception.Message }
$owners = , 101
try { InspectCurrent $null } catch { $_.Exception.Message }`);
    assert.deepEqual(out.trim().split(/\r?\n/), [
      "Port 18899 has multiple owners; refusing to stop anything",
      "Port 18899 is not an inspectable harness.exe",
    ]);
  });

  test("only older backups of the same port are deleted, in the folder for backups and in the home", async () => {
    const root = tempFolder("harness deploy test-");
    const backup = (day, port = 8787) =>
      `backup-pre-202611${day}T000000000-abcdefabcdef-202611${day}T000000000-${port}-0123abcd`;
    const folder = (name, ...backups) => {
      for (const entry of backups) mkdirSync(path.join(root, name, entry, "pre-stop"), { recursive: true });
      return quote(path.join(root, name));
    };
    mkdirSync(path.join(root, "releases"));
    await powerShellOutput(`${functionsOf("deploy.ps1", ["Retention"])}
function Log($Message) {}
$ReleaseRoot = ${quote(path.join(root, "releases"))}; $Port = 8787; $Keep = 2
$HarnessHome = ${folder("home alone", backup("01"), backup("02"), backup("03"), backup("01", 18900))}
Retention
$HarnessHome = ${folder("home", backup("01"), backup("02"), backup("03"), "backup-pre-manual")}
$BackupRoot = ${folder("backups", backup("04"), backup("05"), backup("06"), backup("01", 18900))}
Retention`);
    const left = (name) => readdirSync(path.join(root, name)).sort();
    assert.deepEqual(left("home alone"), [backup("01", 18900), backup("02"), backup("03")]);
    assert.deepEqual(left("home"), [backup("02"), backup("03"), "backup-pre-manual"]);
    assert.deepEqual(left("backups"), [backup("01", 18900), backup("05"), backup("06")]);
  });

  test("a backup needs 1.2 times the size of the database, and nothing for other files", async () => {
    const home = tempFolder("harness deploy test-");
    mkdirSync(path.join(home, "data"));
    writeFileSync(path.join(home, "data", "database.sqlite"), Buffer.alloc(100 * 1024, 1));
    writeFileSync(path.join(home, "data", "blob.bin"), Buffer.alloc(4 * 1024 * 1024, 1));
    writeFileSync(path.join(home, "config.json"), Buffer.alloc(1024, 2));
    const out = await powerShellOutput(`[Console]::OutputEncoding = New-Object Text.UTF8Encoding($false)
${functionsOf("deploy.ps1", ["FormatByteSize", "GetDirectorySizeBytes", "AssertBackupDiskSpace"])}
function Log($Message) {}
foreach ($free in 100KB, 119KB, 120KB) {
  try { AssertBackupDiskSpace ${quote(home)} ${quote(path.join(home, "own backups"))} $free; 'enough' } catch { $_.Exception.Message }
}`);
    const [tooSmall, stillTooSmall, enough] = out.trim().split(/\r?\n/);
    assert.match(
      tooSmall,
      /Insufficient disk space .*required 120\.00 KB .*available 100\.00 KB.*own backups.*可用空间不足/,
    );
    assert.match(stillTooSmall, /available 119\.00 KB/);
    assert.equal(enough, "enough");
  });

  test("a backup that fails leaves nothing behind, and ends the deploy before anything is stopped", async () => {
    const root = tempFolder("harness deploy test-");
    const backUp = source.slice(source.indexOf("    if ($BackupNeeded) {"), source.indexOf("    $Stopped = $true"));
    const out = await powerShellOutput(`
$HarnessHome = $BackupRoot = ${quote(root)}
$Stamp = '20261202T000000000'; $Hash = 'abcdef0123456789'; $RunId = 'test'; $Port = 18899
$Target = [pscustomobject]@{}; $Previous = $null; $Backup = $null; $BackupNeeded = $true
function Log($Message) { $Message }
function AssertBackupDiskSpace {}
function JsonWrite {}
function CopySnapshot([string]$Destination) {
  $null = New-Item -ItemType Directory -Path $Destination -Force
  [IO.File]::WriteAllText((Join-Path $Destination 'partial.tmp'), 'half')
  throw 'no space left'
}
try { ${backUp}; 'went on' } catch { "$($_.Exception.Message), backup=$Backup" }`);
    assert.match(out, /Cleaned up incomplete backup directory/);
    assert.match(out.trim(), /^no space left, backup=$/m);
    assert.deepEqual(readdirSync(root), []);
  });

  test("the folder for backups is made; without its drive the home takes the backups", async () => {
    const home = tempFolder("harness deploy test-");
    const configured = path.join(home, "new", "backups");
    const out = await powerShellOutput(`${functionsOf("deploy.ps1", ["ResolveBackupRoot"])}
function Log($Message) { Write-Host $Message }
"first: $(ResolveBackupRoot ${quote(home)} ${quote(configured)} -CreateIfMissing)"
"second: $(ResolveBackupRoot ${quote(home)} 'Q:\\no such drive' -CreateIfMissing)"`);
    const [first, warning, second] = out.trim().split(/\r?\n/);
    assert.deepEqual([first, second], [`first: ${configured}`, `second: ${home}`]);
    assert.match(warning, /^WARNING:.*falling back/);
    assert.equal(existsSync(configured), true);
  });
});
