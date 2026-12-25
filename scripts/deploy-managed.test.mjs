// Synthetic PowerShell tests; no real deployment, CIM calls, or installed CLI.

import assert from "node:assert/strict";
import { existsSync, mkdirSync, readdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  functionsOf,
  headCommit,
  load,
  powerShellOutput,
  quote,
  repo,
  runPowerShell,
  runScript,
  scripts,
  windowsOnly,
} from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const root = tempDir("managed");
/** Defines functions of deploy.ps1 and the settings that they read. */
const setup = (...functions) => `
    ${load("deploy/lib/common.ps1")}
${load("deploy/lib/instance.ps1")}
    $Force=$false; $ReleaseRoot=${quote(path.join(root, "releases"))}; $Port=18899; $LanAddress=@('none')
    $HarnessHome=${quote(path.join(root, "profile with spaces"))}; $Utf8=[Text.UTF8Encoding]::new($false)
    ${functionsOf("deploy.ps1", functions)}`;

test(
  "managed launch passes flags rather than a nested serve command, with stable per-home pipe",
  windowsOnly,
  async () => {
    await powerShellOutput(`
    ${setup("NewReleaseDescriptor", "KeeperEndpoint", "KeeperLaunchDescriptor")}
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
  `);
  },
);

test(
  "managed inspection reconciles stale disk state, then stops the keeper rather than the brain",
  windowsOnly,
  async () => {
    const brainDir = path.join(root, "release-b"),
      priorDir = path.join(root, "release-c");
    for (const [dir, char] of [
      [brainDir, "b"],
      [priorDir, "c"],
    ]) {
      mkdirSync(dir, { recursive: true });
      writeFileSync(
        path.join(dir, "deploy-release.json"),
        JSON.stringify({ commit: char.repeat(40), hot_protocol: 1 }),
      );
    }
    await powerShellOutput(`
    ${setup("NewReleaseDescriptor", "OptionValue", "ResolveKeeperRelease", "InspectManaged", "InspectCurrent", "RecordedKeeper", "RunningKeeper", "StopOwned")}
    $epoch=[datetime]::new(1970,1,1,0,0,0,[DateTimeKind]::Utc)
    $keeper=[pscustomobject]@{id=101;ticks=$epoch.Ticks;exe=(Join-Path $HarnessHome 'keeper/harness.exe');endpoint='test-endpoint'}
    $state=[pscustomobject]@{current=(NewReleaseDescriptor ('a'*40) (Join-Path $HarnessHome 'a'));previous=$null;keeper=$keeper}
    $script:active=$true
    $script:listener=202
    $script:busy=$false
    function InvokeKeeper($exe,$argv) {
      [pscustomobject]@{keeper_pid=101;live_deploy_enabled=$true;deployment_in_progress=$script:busy;
        brain_pid=202;brain_commit=('b'*40);brain_release=${quote(brainDir)};
        previous_brain_commit=('c'*40);previous_brain_release=${quote(priorDir)}}
    }
    function Get-Process([int]$Id,$ErrorAction) {
      if ($script:active) {[pscustomobject]@{StartTime=$epoch}}
    }
    function Get-HarnessListenerIds($Port) {$script:listener}
    function Get-CimInstance($Class,$Filter) {
      if ($Filter -eq 'ProcessId=101') {[pscustomobject]@{ExecutablePath=$keeper.exe}}
      else {
        [pscustomobject]@{Name='harness.exe';ParentProcessId=101;ExecutablePath=(Join-Path ${quote(brainDir)} 'harness.exe');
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
  `);
  },
);

test(
  "-Force takes over a stuck hot deployment or a dead release listener; a healthy service keeps every guard",
  windowsOnly,
  async () => {
    const releases = path.join(root, "releases");
    const brainDir = path.join(releases, "bbbbbbbbbbbb");
    mkdirSync(brainDir, { recursive: true });
    writeFileSync(
      path.join(brainDir, "deploy-release.json"),
      JSON.stringify({ commit: "b".repeat(40), hot_protocol: 1 }),
    );
    await powerShellOutput(`
    ${setup("NewReleaseDescriptor", "OptionValue", "ResolveKeeperRelease", "InspectManaged", "InspectCurrent", "RecordedKeeper", "RunningKeeper", "StopOwned")}
    $epoch=[datetime]::new(1970,1,1,0,0,0,[DateTimeKind]::Utc)
    $keeper=[pscustomobject]@{id=101;ticks=$epoch.Ticks;exe=(Join-Path $HarnessHome 'keeper/harness.exe');endpoint='test-endpoint'}
    $state=[pscustomobject]@{current=(NewReleaseDescriptor ('a'*40) (Join-Path $HarnessHome 'a'));previous=$null;keeper=$keeper}
    $script:alive=@{101=$true;202=$true;303=$false}
    $script:busy=$true; $script:last='queued'; $script:healthy=$false; $script:brain=202; $script:listener=@(202)
    $script:stray='harness.exe'; $script:strayDir=${quote(brainDir)}
    $script:killed=@()
    function InvokeKeeper($exe,$argv) {
      [pscustomobject]@{keeper_pid=101;live_deploy_enabled=$true;deployment_in_progress=$script:busy;last_deploy_status=$script:last;
        brain_pid=$script:brain;brain_commit=('b'*40);brain_release=${quote(brainDir)};
        last_brain_commit=('b'*40);last_brain_release=${quote(brainDir)}}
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
    $script:strayDir=${quote(brainDir)}
    $owner=InspectCurrent $state
    if ($owner.stray.id -ne 303) {throw 'stray not recorded'}
    StopOwned $owner
    if (($script:killed -join ',') -ne '101,303') {throw "kill order: $($script:killed)"}
  `);
  },
);

test("a keeper is gone when another program has its process number", windowsOnly, async () => {
  await powerShellOutput(`
    ${setup("InspectManaged", "InspectCurrent", "RecordedKeeper")}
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
  `);
});

test(
  "explicit same-release managed cold restart keeps the real prior release available for rollback",
  windowsOnly,
  async () => {
    await powerShellOutput(`
    ${setup("NewReleaseDescriptor", "RunningKeeper", "PlanColdSlots")}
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
  `);
  },
);

test(
  "exact external-hot verdict follows the queued id; no fallback on refusal or a mismatched keeper",
  windowsOnly,
  async () => {
    await powerShellOutput(`
    ${setup("WaitHotResult")}
    $keeper=[pscustomobject]@{id=101;exe='keeper.exe';endpoint='test-endpoint'}
    function Start-Sleep([int]$Milliseconds){}
    function InvokeKeeper($exe,$argv){
      if (($argv -join ' ') -ne 'keeper status test-endpoint 17') {throw "wrong status argument: $argv"}
      $script:calls++
      $v=if($script:calls -eq 1){'queued'}else{$script:terminal}
      [pscustomobject]@{deploy_id=17;keeper_pid=$script:replyPid;status=[pscustomobject]@{status=$v;reason='fixture reason'}}
    }
    $script:replyPid=101
    foreach ($terminal in @('not_switched','rolled_back','recovery_failed','switched')) {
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
  `);
  },
);

test("hot release identity matches the keeper canonical path through a junction", windowsOnly, async () => {
  const real = path.join(root, "releases-real"),
    link = path.join(root, "releases-link");
  mkdirSync(path.join(real, "aaaaaaaaaaaa"), { recursive: true });
  mkdirSync(path.join(real, "bbbbbbbbbbbb"), { recursive: true });
  symlinkSync(real, link, "junction");
  await powerShellOutput(`
    ${setup("NewReleaseDescriptor", "CanonicalPath", "SameRelease")}
    $target=NewReleaseDescriptor ('a'*40) ${quote(path.join(link, "aaaaaaaaaaaa"))}
    $served=NewReleaseDescriptor ('a'*40) ${quote(path.join(real, "aaaaaaaaaaaa"))}
    $other=NewReleaseDescriptor ('a'*40) ${quote(path.join(real, "bbbbbbbbbbbb"))}
    if (!(SameRelease $served ('a'*40) $target)) {throw 'junction release was not recognized'}
    if (SameRelease $served ('b'*40) $target) {throw 'commit mismatch accepted'}
    if (SameRelease $other ('a'*40) $target) {throw 'different release accepted'}
  `);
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
  const bound = secs(
    readFileSync(path.join(scripts, "deploy/lib/keeper.ps1"), "utf8"),
    /function WaitHotResult[\s\S]*?TotalSeconds -lt (\d+)\)/,
  );
  assert.ok(bound > worst, `WaitHotResult polls ${bound}s; keeper may need ${worst}s`);
});

test("hot verification reads the keeper state and rejects a stale PID without rewriting it", windowsOnly, async () => {
  const file = path.join(root, "state-verification.json");
  const make = (pid) =>
    JSON.stringify({
      current: { commit: "new", release: "release-new" },
      previous: { commit: "old", release: "release-old" },
      process_id: pid,
      keeper: { id: 1 },
    });
  writeFileSync(file, make(2));
  await powerShellOutput(`
    ${setup("AssertHotDeploymentState")}
    $StatePath=${quote(file)}
    $current=@{commit='new';release='release-new'}; $previous=@{commit='old';release='release-old'}
    $brain=@{id=2;keeper=@{id=1}}
    AssertHotDeploymentState $current $previous $brain
    $brain.id=3
    try { AssertHotDeploymentState $current $previous $brain; throw 'accepted stale state' }
    catch { if ($_.Exception.Message -notlike '*keeper deploy state does not match*') {throw} }
  `);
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

test(
  "a hot switch installs the CLI and prunes old copies; a copy still in use does not fail it",
  windowsOnly,
  async () => {
    const run = await hotDeploy("switched");
    assert.equal(run.status, 0, run.out);
    const steps = ["state checked", "smoke", "cli installed", "history: hot-switched", "pruned"];
    assert.deepEqual(
      run.stdout.split(/\r?\n/).filter((line) => steps.includes(line)),
      steps,
    );
    assert.match(run.stdout, /copy still in use/);
  },
);

test(
  "a hot deployment the keeper did not switch ends with an error and leaves the CLI alone",
  windowsOnly,
  async () => {
    const run = await hotDeploy("rolled_back");
    assert.equal(run.status, 1, run.out);
    assert.match(run.stdout, /history: hot-rolled_back/);
    assert.doesNotMatch(run.stdout, /cli installed|pruned/);
  },
);

test("pruning keeps the newest copy, no matter which script wrote it", windowsOnly, async () => {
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
    PrunePreviousCopies ${quote(path.join(dir, "state.json"))}
  `);
  assert.equal(run.status, 0, run.out);
  assert.deepEqual(readdirSync(dir).sort(), [newest, unrelated].sort());
});

test("SkipCliInstall leaves a spare rehearsal without CLI files or user PATH writes", windowsOnly, async () => {
  const bin = path.join(root, "must-not-install");
  const result = await powerShellOutput(`
    ${setup("InstallCli", "PruneDeploymentCopies")}
    $SkipCliInstall=$true
    $DryRun=$false
    function Log($text){Write-Host $text}
    function GetUserPath {throw 'should not read user PATH'}
    function SetUserPath($value){throw 'should not change user PATH'}
    $StatePath=Join-Path $HarnessHome 'fixture-state.json'
    function PrunePreviousCopies($file) { if ($file -ne $StatePath) {throw 'should not prune installed CLI copies'} }
    InstallCli ([pscustomobject]@{exe='file-must-not-be-opened.exe'}) ${quote(bin)}
    PruneDeploymentCopies
  `);
  assert.match(result, /Skipped CLI install and User PATH update/);
  assert.equal(existsSync(bin), false);
});

test("hot DryRun does not create home or release directories and has no cold fallback", windowsOnly, async () => {
  const home = path.join(root, "dry-home"),
    releases = path.join(root, "dry-releases");
  const folders = ["-HarnessHome", home, "-ReleaseRoot", releases];
  const run = await runScript(
    "deploy.ps1",
    [headCommit(), "-Port", "18899", ...folders, "-LanAddress", "none", "-Hot", "-DryRun"],
    { env: { ...process.env, USERPROFILE: root } },
  );
  assert.equal(run.status, 0, run.out);
  assert.match(run.stdout, /DRY RUN HOT:.*never cold-stop or fall back/);
  assert.equal(existsSync(home), false);
  assert.equal(existsSync(releases), false);
});
