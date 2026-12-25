// Synthetic PowerShell tests; no real deployment, CIM calls, or installed CLI.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { functionsOf, runPowerShell } from "./test/powershell.mjs";

const repo = fileURLToPath(new URL("../", import.meta.url));
const deploy = path.join(repo, "scripts", "deploy.ps1");
const pwsh = process.env.PWSH || (process.platform === "win32" ? "powershell.exe" : "pwsh");
const root = mkdtempSync(path.join(tmpdir(), "minar-managed-test-"));
const q = (s) => "'" + s.replaceAll("'", "''") + "'";
test.after(() => rmSync(root, { recursive: true, force: true }));

function shell(commands, fns = []) {
  const code = `$ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
    . ${q(path.join(repo, "scripts", "instance-tools.ps1"))}
    $Force=$false; $ReleaseRoot=${q(path.join(root, "releases"))}; $Port=18899; $HarnessHome=${q(path.join(root, "profile with spaces"))}; $LanAddress=@('none')
    $Utf8=[Text.UTF8Encoding]::new($false)
    $ast=[Management.Automation.Language.Parser]::ParseFile(${q(deploy)},[ref]$null,[ref]$null)
    foreach ($name in @(${fns.map(q).join(",")})) {
      $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true)
      Invoke-Expression $fn.Extent.Text
    }
    ${commands}`;
  const run = spawnSync(
    pwsh,
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { cwd: repo, encoding: "utf8", windowsHide: true, timeout: 30000 },
  );
  assert.ifError(run.error);
  assert.equal(run.status, 0, run.stdout + run.stderr);
  return run.stdout;
}

test("managed launch passes flags rather than a nested serve command, with stable per-home pipe", () => {
  const result = shell(
    `
    $a=NewReleaseDescriptor ('a'*40) (Join-Path $HarnessHome 'release one')
    $endpoint=KeeperEndpoint
    $launch=KeeperLaunchDescriptor $a $endpoint (Join-Path $HarnessHome 'deploy-state-18899.json')
    if (!$launch.arguments.Contains("--deploy-state " + (QuoteArg (Join-Path $HarnessHome 'deploy-state-18899.json')))) {throw $launch.arguments}
    if ((KeeperLaunchDescriptor $a $endpoint).arguments -match '--deploy-state') {throw 'legacy keeper received new flag'}
    if ($launch.arguments -notmatch ' -- --port 18899 --data-dir ' -or
        $launch.arguments -match '--web-dist| -- serve' -or
        $launch.arguments -notmatch '--auth-dir "[^"]+profile with spaces"') {throw $launch.arguments}
    if ($endpoint -ne (KeeperEndpoint)) {throw 'endpoint drift'}
    $Port++
    if ($endpoint -eq (KeeperEndpoint)) {throw 'endpoint collision'}
    Write-Output 'LAUNCH_OK'
  `,
    ["NewReleaseDescriptor", "KeeperEndpoint", "KeeperLaunchDescriptor"],
  );
  assert.match(result, /LAUNCH_OK/);
});

test("managed inspection reconciles stale disk state, then stops the keeper rather than the brain", () => {
  const brainDir = path.join(root, "release-b"),
    priorDir = path.join(root, "release-c");
  for (const [dir, char] of [
    [brainDir, "b"],
    [priorDir, "c"],
  ]) {
    mkdirSync(dir, { recursive: true });
    writeFileSync(path.join(dir, "deploy-release.json"), JSON.stringify({ commit: char.repeat(40), hot_protocol: 1 }));
  }
  const result = shell(
    `
    $epoch=[datetime]::new(1970,1,1,0,0,0,[DateTimeKind]::Utc)
    $keeper=[pscustomobject]@{id=101;ticks=$epoch.Ticks;exe=(Join-Path $HarnessHome 'keeper/harness.exe');endpoint='test-endpoint'}
    $state=[pscustomobject]@{current=(NewReleaseDescriptor ('a'*40) (Join-Path $HarnessHome 'a'));previous=$null;keeper=$keeper}
    $script:active=$true
    $script:listener=202
    $script:busy=$false
    function InvokeKeeper($exe,$argv) {
      [pscustomobject]@{keeper_pid=101;live_deploy_enabled=$true;deployment_in_progress=$script:busy;
        brain_pid=202;brain_commit=('b'*40);brain_release=${q(brainDir)};
        previous_brain_commit=('c'*40);previous_brain_release=${q(priorDir)}}
    }
    function Get-Process([int]$Id,$ErrorAction) {
      if ($script:active) {[pscustomobject]@{StartTime=$epoch}}
    }
    function Get-HarnessListenerIds($Port) {$script:listener}
    function Get-CimInstance($Class,$Filter) {
      if ($Filter -eq 'ProcessId=101') {[pscustomobject]@{ExecutablePath=$keeper.exe}}
      else {
        [pscustomobject]@{Name='harness.exe';ParentProcessId=101;ExecutablePath=(Join-Path ${q(brainDir)} 'harness.exe');
          CommandLine=('--data-dir '+(QuoteArg (Join-Path $HarnessHome 'data'))+' --auth-dir '+(QuoteArg $HarnessHome))}
      }
    }
    function Log($text){}
    function Test-HarnessPortInUse($Port) {$script:active}
    function taskkill.exe {
      if (($args -join ' ') -ne '/PID 101 /T /F') {throw "wrong stop: $args"}
      $script:active=$false
      $global:LASTEXITCODE=0
    }
    $owner=InspectCurrent $state
    if ($owner.brain_id -ne 202 -or $owner.descriptor.commit -ne ('b'*40) -or
        $owner.previous.commit -ne ('c'*40)) {throw 'stale state was trusted'}
    $script:listener=204
    try { InspectCurrent $state; throw 'expected rejection' }
    catch { if ($_.Exception.Message -ne 'Keeper brain does not own the listener') {throw} }
    $script:listener=202
    $script:busy=$true
    try { InspectCurrent $state; throw 'expected rejection' }
    catch { if ($_.Exception.Message -notlike '*deployment in progress*') {throw} }
    $script:busy=$false
    StopOwned $owner
    if ($script:active) {throw 'failed to stop'}
    Write-Output 'OWNERSHIP_OK'
  `,
    [
      "NewReleaseDescriptor",
      "OptionValue",
      "ResolveKeeperRelease",
      "InspectManaged",
      "InspectCurrent",
      "RunningKeeper",
      "StopOwned",
    ],
  );
  assert.match(result, /OWNERSHIP_OK/);
});

test("-Force takes over a stuck hot deployment or a dead release listener; a healthy service keeps every guard", () => {
  const releases = path.join(root, "releases");
  const brainDir = path.join(releases, "bbbbbbbbbbbb");
  mkdirSync(brainDir, { recursive: true });
  writeFileSync(
    path.join(brainDir, "deploy-release.json"),
    JSON.stringify({ commit: "b".repeat(40), hot_protocol: 1 }),
  );
  const result = shell(
    `
    $epoch=[datetime]::new(1970,1,1,0,0,0,[DateTimeKind]::Utc)
    $keeper=[pscustomobject]@{id=101;ticks=$epoch.Ticks;exe=(Join-Path $HarnessHome 'keeper/harness.exe');endpoint='test-endpoint'}
    $state=[pscustomobject]@{current=(NewReleaseDescriptor ('a'*40) (Join-Path $HarnessHome 'a'));previous=$null;keeper=$keeper}
    $script:alive=@{101=$true;202=$true;303=$false}
    $script:busy=$true; $script:last='queued'; $script:healthy=$false; $script:brain=202; $script:listener=@(202)
    $script:stray='harness.exe'; $script:strayDir=${q(brainDir)}
    $script:killed=@()
    function InvokeKeeper($exe,$argv) {
      [pscustomobject]@{keeper_pid=101;live_deploy_enabled=$true;deployment_in_progress=$script:busy;last_deploy_status=$script:last;
        brain_pid=$script:brain;brain_commit=('b'*40);brain_release=${q(brainDir)};
        last_brain_commit=('b'*40);last_brain_release=${q(brainDir)}}
    }
    function Test-HarnessResponsive($Port) {$script:healthy}
    function Get-Process([int]$Id,$ErrorAction) { if ($script:alive[$Id]) {[pscustomobject]@{StartTime=$epoch}} }
    function Get-HarnessListenerIds($Port) {$script:listener}
    function Get-CimInstance($Class,$Filter) {
      if ($Filter -eq 'ProcessId=101') {[pscustomobject]@{ExecutablePath=$keeper.exe}}
      else {[pscustomobject]@{Name=$script:stray;ParentProcessId=101;ExecutablePath=(Join-Path $script:strayDir 'harness.exe');CommandLine=''}}
    }
    function Log($text){}
    function Test-HarnessPortInUse($Port) {$script:alive[303] -or $script:alive[202]}
    function taskkill.exe {
      $id=[int]($args[1]); $script:killed+=$id; $script:alive[$id]=$false
      if ($id -eq 101) {$script:alive[202]=$false}
      $global:LASTEXITCODE=0
    }
    function Rejects($pattern) {
      try { InspectCurrent $state | Out-Null } catch { if ($_.Exception.Message -like $pattern) {return $true}; throw }
      return $false
    }
    $Force=$false
    $script:last='committed_unconfirmed'
    if (!(Rejects '*deployment in progress*')) {throw 'unforced takeover'}
    $Force=$true; $script:last='queued'; $script:healthy=$true
    if (!(Rejects '*deployment in progress*')) {throw 'healthy deployment was taken over'}
    $script:last='committed_unconfirmed'
    $owner=InspectCurrent $state
    if ($owner.brain_id -or $owner.descriptor.commit -ne ('b'*40) -or $owner.keeper.id -ne 101) {throw 'takeover owner wrong'}
    $script:last='queued'; $script:healthy=$false
    if ((InspectCurrent $state).brain_id) {throw 'unresponsive takeover wrong'}
    StopOwned $owner
    if (($script:killed -join ',') -ne '101') {throw "killed $($script:killed)"}
    $script:alive=@{101=$true;202=$false;303=$true}; $script:killed=@()
    $script:busy=$false; $script:brain=$null; $script:listener=@(303)
    $Force=$false
    if (!(Rejects '*unexpected process owns the listener*')) {throw 'unforced stray kill'}
    $Force=$true; $script:healthy=$true
    if (!(Rejects '*unexpected process owns the listener*')) {throw 'responsive listener killed'}
    $script:healthy=$false; $script:stray='other.exe'
    if (!(Rejects '*unexpected process owns the listener*')) {throw 'non-harness process killed'}
    $script:stray='harness.exe'; $script:strayDir=Join-Path $HarnessHome 'elsewhere'
    if (!(Rejects '*unexpected process owns the listener*')) {throw 'process outside releases killed'}
    $script:strayDir=${q(brainDir)}
    $owner=InspectCurrent $state
    if ($owner.stray.id -ne 303) {throw 'stray not recorded'}
    StopOwned $owner
    if (($script:killed -join ',') -ne '101,303') {throw "kill order: $($script:killed)"}
    Write-Output 'TAKEOVER_OK'
  `,
    [
      "NewReleaseDescriptor",
      "OptionValue",
      "ResolveKeeperRelease",
      "InspectManaged",
      "InspectCurrent",
      "RunningKeeper",
      "StopOwned",
    ],
  );
  assert.match(result, /TAKEOVER_OK/);
});

test("a keeper is gone when another program has its process number", () => {
  const result = shell(
    `
    $epoch=[datetime]::new(1970,1,1,0,0,0,[DateTimeKind]::Utc)
    $keeper=[pscustomobject]@{id=101;ticks=$epoch.Ticks;exe=(Join-Path $HarnessHome 'keeper/harness.exe');endpoint='test-endpoint'}
    $state=[pscustomobject]@{current=$null;previous=$null;keeper=$keeper}
    function Get-Process([int]$Id,$ErrorAction) {$script:process}
    function Get-CimInstance($Class,$Filter) {[pscustomobject]@{ExecutablePath=$script:exe}}
    function Get-HarnessListenerIds($Port) {$script:listener}
    function InvokeKeeper {[pscustomobject]@{keeper_pid=999;live_deploy_enabled=$true}}
    function Refused($pattern) {
      try { InspectCurrent $state; throw 'expected rejection' } catch { if ($_.Exception.Message -notlike $pattern) {throw} }
    }

    $later=[pscustomobject]@{StartTime=$epoch.AddDays(1)}
    # Windows shows neither the path nor the start time of a program of another user.
    $hidden=New-Object psobject | Add-Member ScriptProperty StartTime {throw 'Access is denied'} -PassThru
    foreach ($other in @(@{exe=$null;process=$hidden}, @{exe='C:/other.exe';process=$later}, @{exe=$keeper.exe;process=$later})) {
      $script:exe=$other.exe; $script:process=$other.process
      $script:listener=@()
      if (InspectCurrent $state) {throw 'another program was taken for the keeper'}
      $script:listener=@(303)
      Refused '*keeper is gone but the listener is occupied*'
    }

    $script:exe=$keeper.exe; $script:process=[pscustomobject]@{StartTime=$epoch}
    Refused 'Managed keeper status does not match deploy state'
    Write-Output 'NUMBER_OK'
  `,
    ["InspectManaged", "InspectCurrent"],
  );
  assert.match(result, /NUMBER_OK/);
});

test("hot verdict polling accepts rolled_back as a terminal verdict", () => {
  assert.match(readFileSync(deploy, "utf8"), /'rolled_back' \{ return \$status \}/);
});

test("explicit same-release managed cold restart keeps the real prior release available for rollback", () => {
  const result = shell(
    `
    $b=NewReleaseDescriptor ('b'*40) (Join-Path $HarnessHome 'b')
    $a=NewReleaseDescriptor ('a'*40) (Join-Path $HarnessHome 'a')
    $state=[pscustomobject]@{current=$a;previous=$null}
    $owner=[pscustomobject]@{descriptor=$b;previous=$a;keeper=@{id=101};brain_id=202}
    try { PlanColdSlots $owner $state $b $true $true; throw 'expected rejection' }
    catch { if ($_.Exception.Message -notlike '*Already current*') {throw} }
    $same=PlanColdSlots $owner $state $b $true $true -ExplicitManaged
    if ($same.restart.commit -ne $b.commit -or $same.previous.commit -ne $a.commit -or
        $same.recoveryPrevious.commit -ne $a.commit) {throw 'same-release restart rewrote rollback history'}
    $older=PlanColdSlots $owner $state $a $true $false
    if ($older.previous.commit -ne $b.commit) {throw 'older target erased the running release'}
    Write-Output 'RESTART_OK'
  `,
    ["NewReleaseDescriptor", "RunningKeeper", "PlanColdSlots"],
  );
  assert.match(result, /RESTART_OK/);
});

test("exact external-hot verdict follows the queued id; no fallback on refusal or a mismatched keeper", () => {
  const result = shell(
    `
    $keeper=[pscustomobject]@{id=101;exe='keeper.exe';endpoint='test-endpoint'}
    function Start-Sleep([int]$Milliseconds){}
    function InvokeKeeper($exe,$argv){
      if (($argv -join ' ') -ne 'keeper status test-endpoint 17') {throw "wrong status argument: $argv"}
      $script:calls++
      $v=if($script:calls -eq 1){'queued'}else{$script:terminal}
      [pscustomobject]@{deploy_id=17;keeper_pid=$script:replyPid;status=[pscustomobject]@{status=$v;reason='fixture reason'}}
    }
    $script:replyPid=101
    foreach ($terminal in @('not_switched','recovery_failed','switched')) {
      $script:calls=0; $script:terminal=$terminal
      $result=WaitHotResult $keeper 17
      if ($result.deploy_id -ne 17 -or $result.keeper_pid -ne 101 -or
          $result.status.status -ne $terminal -or $result.status.reason -ne 'fixture reason' -or $script:calls -ne 2) {
        throw 'terminal verdict changed'
      }
    }
    $script:replyPid=102
    try { WaitHotResult $keeper 17; throw 'expected rejection' }
    catch { if ($_.Exception.Message -notlike '*lost its keeper identity*no cold fallback*') {throw} }
    Write-Output 'VERDICT_OK'
  `,
    ["WaitHotResult"],
  );
  assert.match(result, /VERDICT_OK/);
});

test("hot release identity matches the keeper canonical path through a junction", {
  skip: process.platform !== "win32",
}, () => {
  const real = path.join(root, "releases-real"),
    link = path.join(root, "releases-link");
  mkdirSync(path.join(real, "aaaaaaaaaaaa"), { recursive: true });
  mkdirSync(path.join(real, "bbbbbbbbbbbb"), { recursive: true });
  symlinkSync(real, link, "junction");
  const result = shell(
    `
    $target=NewReleaseDescriptor ('a'*40) ${q(path.join(link, "aaaaaaaaaaaa"))}
    $served=NewReleaseDescriptor ('a'*40) ${q(path.join(real, "aaaaaaaaaaaa"))}
    $other=NewReleaseDescriptor ('a'*40) ${q(path.join(real, "bbbbbbbbbbbb"))}
    if (!(SameRelease $served ('a'*40) $target)) {throw 'junction release was not recognized'}
    if (SameRelease $served ('b'*40) $target) {throw 'commit mismatch accepted'}
    if (SameRelease $other ('a'*40) $target) {throw 'different release accepted'}
    Write-Output 'CANONICAL_OK'
  `,
    ["NewReleaseDescriptor", "CanonicalPath", "SameRelease"],
  );
  assert.match(result, /CANONICAL_OK/);
});

test("hot verdict polling outlasts the keeper worst-case rollback path", () => {
  const managed = readFileSync(path.join(repo, "crates", "cli", "src", "hot_managed.rs"), "utf8");
  const handoff = readFileSync(path.join(repo, "crates", "cli", "src", "hot_switch.rs"), "utf8");
  const secs = (source, pattern) => Number(source.match(pattern)[1]);
  const cutover = (name) => secs(managed, new RegExp(`${name}: Duration::from_secs\\((\\d+)\\)`));
  const prepare = secs(handoff, /until\((\d+), "prepare"/);
  const attach = secs(handoff, /until\((\d+), phase, p\.attach/);
  const reap = secs(managed, /BRAIN_REAP: Duration = Duration::from_secs\((\d+)\)/);
  // prepare, fence, validate, detach, candidate attach + reap, previous attach,
  // confirmation + grace after GO, then the 1 s confirmed-exit probe.
  const worst =
    prepare +
    cutover("fence") +
    cutover("validate") +
    cutover("detach") +
    attach +
    reap +
    attach +
    cutover("confirmation") +
    cutover("grace") +
    cutover("health_grace") +
    1;
  const bound = secs(readFileSync(deploy, "utf8"), /function WaitHotResult[\s\S]*?TotalSeconds -lt (\d+)\)/);
  assert.ok(bound > worst, `WaitHotResult polls ${bound}s; keeper may need ${worst}s`);
});

test("hot verification reads the keeper state and rejects a stale PID without rewriting it", () => {
  const file = path.join(root, "state-verification.json");
  const make = (pid) =>
    JSON.stringify({
      current: { commit: "new", release: "release-new" },
      previous: { commit: "old", release: "release-old" },
      process_id: pid,
      keeper: { id: 1 },
    });
  writeFileSync(file, make(2));
  const result = shell(
    `
    $StatePath=${q(file)}
    $current=@{commit='new';release='release-new'}; $previous=@{commit='old';release='release-old'}
    $brain=@{id=2;keeper=@{id=1}}
    AssertHotDeploymentState $current $previous $brain
    $brain.id=3
    try { AssertHotDeploymentState $current $previous $brain; throw 'accepted stale state' }
    catch { if ($_.Exception.Message -notlike '*keeper deploy state does not match*') {throw} }
    Write-Output 'STATE_OK'
  `,
    ["AssertHotDeploymentState"],
  );
  assert.match(result, /STATE_OK/);
  assert.equal(readFileSync(file, "utf8"), make(2));
});

// Every step of a hot deployment that touches the system is replaced by a line of output.
const hotDeploy = (verdict) =>
  runPowerShell(`
    ${functionsOf("deploy.ps1", ["RunningKeeper", "InvokeHotDeploy"])}
    $script:serving = 'old'
    function Log($text) { Write-Host "log: $text" }
    function HasKeeperProtocol { $true }
    function SameRelease($descriptor) { $descriptor.commit -eq 'new' }
    function InvokeKeeper { [pscustomobject]@{status = 'queued'; deploy_id = 7} }
    function WaitHotResult { [pscustomobject]@{deploy_id = 7; status = [pscustomobject]@{status = '${verdict}'; reason = 'fixture'}} }
    function WaitManagedOwner { [pscustomobject]@{brain_id = 2; brain_ticks = 20; descriptor = [pscustomobject]@{commit = 'new'}} }
    function AssertHotDeploymentState { Write-Host 'state checked' }
    function SaveDeployment { throw 'the keeper writes the deploy state' }
    function Smoke { Write-Host 'smoke' }
    function InstallCli { Write-Host 'cli installed' }
    function PruneDeploymentCopies { Write-Host 'pruned'; throw 'copy still in use' }
    function WriteHistory($result) { Write-Host "history: $result" }
    $keeper = [pscustomobject]@{id = $PID; exe = 'keeper.exe'; endpoint = 'pipe'}
    $owner = [pscustomobject]@{brain_id = 1; keeper = $keeper; keeper_writes_deploy_state = $true; descriptor = [pscustomobject]@{commit = 'old'}}
    InvokeHotDeploy ([pscustomobject]@{commit = 'new'; release = 'release-new'}) $owner $null
  `);

test("a hot switch installs the CLI and prunes old copies; a copy still in use does not fail it", async () => {
  const run = await hotDeploy("switched");
  assert.equal(run.status, 0, run.out);
  const steps = ["state checked", "smoke", "cli installed", "history: hot-switched", "pruned"];
  assert.deepEqual(
    run.stdout.split(/\r?\n/).filter((line) => steps.includes(line)),
    steps,
  );
  assert.match(run.stdout, /copy still in use/);
});

test("a hot deployment the keeper did not switch ends with an error and leaves the CLI alone", async () => {
  const run = await hotDeploy("rolled_back");
  assert.equal(run.status, 1, run.out);
  assert.match(run.stdout, /history: hot-rolled_back/);
  assert.doesNotMatch(run.stdout, /cli installed|pruned/);
});

test("pruning keeps the newest copy, no matter which script wrote it", async () => {
  const dir = path.join(root, "prune");
  mkdirSync(dir);
  const copy = (run) => `state.json.${run}-18899-0123abcd.${"0".repeat(32)}.previous`;
  const newest = copy("20260103T000000000");
  const unrelated = "state.json.my-own-copy.previous";
  for (const name of [copy("20260101T000000000"), copy("service-20260102T000000000"), newest, unrelated])
    writeFileSync(path.join(dir, name), "{}");
  const run = await runPowerShell(`
    ${functionsOf("deploy.ps1", ["PrunePreviousCopies"])}
    function Log($text) { Write-Host $text }
    PrunePreviousCopies ${q(path.join(dir, "state.json"))}
  `);
  assert.equal(run.status, 0, run.out);
  assert.deepEqual(readdirSync(dir).sort(), [newest, unrelated].sort());
});

test("SkipCliInstall leaves a spare rehearsal without CLI files or user PATH writes", () => {
  const bin = path.join(root, "must-not-install");
  const result = shell(
    `
    $SkipCliInstall=$true
    $DryRun=$false
    function Log($text){Write-Host $text}
    function GetUserPath {throw 'should not read user PATH'}
    function SetUserPath($value){throw 'should not change user PATH'}
    $StatePath=Join-Path $HarnessHome 'fixture-state.json'
    function PrunePreviousCopies($file) { if ($file -ne $StatePath) {throw 'should not prune installed CLI copies'} }
    InstallCli ([pscustomobject]@{exe='file-must-not-be-opened.exe'}) ${q(bin)}
    PruneDeploymentCopies
  `,
    ["InstallCli", "PruneDeploymentCopies"],
  );
  assert.match(result, /Skipped CLI install and User PATH update/);
  assert.equal(existsSync(bin), false);
});

test("hot DryRun does not create home or release directories and has no cold fallback", () => {
  const home = path.join(root, "dry-home"),
    releases = path.join(root, "dry-releases");
  const commit = spawnSync("git", ["rev-parse", "HEAD"], { cwd: repo, encoding: "utf8" }).stdout.trim();
  assert.match(commit, /^[a-f\d]{40}$/);
  const result = spawnSync(
    pwsh,
    [
      "-NoProfile",
      "-NonInteractive",
      "-File",
      deploy,
      commit,
      "-Port",
      "18899",
      "-HarnessHome",
      home,
      "-ReleaseRoot",
      releases,
      "-LanAddress",
      "none",
      "-Hot",
      "-DryRun",
    ],
    { cwd: repo, encoding: "utf8", windowsHide: true, timeout: 30000, env: { ...process.env, USERPROFILE: root } },
  );
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /DRY RUN HOT:.*never cold-stop or fall back/);
  assert.equal(existsSync(home), false);
  assert.equal(existsSync(releases), false);
});
