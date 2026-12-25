#requires -Version 5.1
<# Fast dev hot-deploy directly from the current working tree (no commit required).
   Compiles with --profile hot (incremental + lld-link), stages a slim release with NTFS
   junctions to bridge/runners/scripts/web/dist, stamps <short>-dev-<timestamp>, triggers
   a keeper hot switch, and verifies /healthz + RPC initialize (<0.5s; skips Claude self-check by default). #>
[CmdletBinding()]
param(
    [ValidateRange(1,65535)][int]$Port = 8787,
    [switch]$DryRun,
    [switch]$StageOnly,
    [switch]$BuildWeb,
    [switch]$SkipWebBuild,
    [switch]$RequireClaudeReady,
    [switch]$SkipSmoke,
    [string]$HarnessHome = (Join-Path $env:USERPROFILE '.harness'),
    [string]$ReleaseRoot = $env:HARNESS_RELEASE_ROOT,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [ValidateRange(1,100)][int]$KeepDevReleases = 5
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
foreach ($part in @('common','instance','keeper','caches')) { . (Join-Path $PSScriptRoot "deploy/lib/$part.ps1") }

$env:GIT_TERMINAL_PROMPT = '0'
$env:npm_config_yes = 'true'
$env:npm_config_audit = 'false'
$env:npm_config_fund = 'false'

$Repo = Split-Path $PSScriptRoot -Parent
$HarnessHome = [IO.Path]::GetFullPath($HarnessHome)
if (!$ReleaseRoot) { $ReleaseRoot = Join-Path $HarnessHome 'releases' }
$ReleaseRoot = [IO.Path]::GetFullPath($ReleaseRoot)
if (!$TargetDir) { $TargetDir = Join-Path $ReleaseRoot '.cargo-target' }
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
$StatePath = Join-Path $HarnessHome "deploy-state-$Port.json"
$Utf8 = New-Object Text.UTF8Encoding($false)
$Locks = @()

function Format-DevStamp([string]$HeadCommit, [DateTime]$Now = [DateTime]::UtcNow) {
    return "$($HeadCommit.Substring(0,8))-dev-$($Now.ToString('yyyyMMddTHHmmss'))"
}
function Get-RunningKeeper($StateFile) {
    if (!(Test-Path -LiteralPath $StateFile -PathType Leaf)) {
        throw "No managed deploy state found at $StateFile; start the service once with deploy.ps1 -Managed"
    }
    $state = Get-Content -Raw -LiteralPath $StateFile | ConvertFrom-Json
    if (!$state.PSObject.Properties['keeper'] -or !$state.keeper) {
        throw "Deploy state $StateFile does not have a managed keeper; start with deploy.ps1 -Managed"
    }
    $keeper = $state.keeper
    $proc = Get-Process -Id $keeper.id -ErrorAction SilentlyContinue
    if (!$proc -or $proc.StartTime.ToUniversalTime().Ticks -ne $keeper.ticks) {
        throw "Recorded keeper PID $($keeper.id) is not running"
    }
    $status = InvokeKeeper $keeper.exe @('keeper','status',$keeper.endpoint)
    if ($status.keeper_pid -ne $keeper.id -or !$status.live_deploy_enabled -or !$status.brain_pid) {
        throw 'Managed keeper is not actively serving a brain'
    }
    if ($status.PSObject.Properties['deployment_in_progress'] -and $status.deployment_in_progress) {
        throw 'Another hot deployment is already in progress'
    }
    return [pscustomobject]@{keeper=$keeper; status=$status}
}
function New-SlimDevStage([string]$RepoPath, [string]$BuiltExe, [string]$StageDir, [string]$HeadCommit, [string]$DevStamp, [uint32]$HotProtocol) {
    $null = [IO.Directory]::CreateDirectory($StageDir)
    $stagedExe = Join-Path $StageDir 'harness.exe'
    Copy-Item -LiteralPath $BuiltExe -Destination $stagedExe -Force
    foreach ($rel in @('bridge','runners','scripts')) {
        $src = Join-Path $RepoPath $rel
        if (!(Test-Path -LiteralPath $src -PathType Container)) { throw "Required working-tree directory missing: $src" }
        Link-DirOrCopy (Join-Path $StageDir $rel) $src
    }
    # The AGY gateway sidecar is launched from <release>/sidecars; without it the brain falls back to the repo path.
    $sidecarsSrc = Join-Path $RepoPath 'sidecars'
    if (Test-Path -LiteralPath $sidecarsSrc -PathType Container) { Link-DirOrCopy (Join-Path $StageDir 'sidecars') $sidecarsSrc }
    $webDistSrc = Join-Path $RepoPath 'web/dist'
    if (!(Test-Path -LiteralPath (Join-Path $webDistSrc 'index.html') -PathType Leaf)) {
        throw "Missing built web UI at $webDistSrc/index.html (pass -BuildWeb or run npm --prefix web run build)"
    }
    Link-DirOrCopy (Join-Path $StageDir 'web/dist') $webDistSrc
    $manifest = [ordered]@{
        commit = $HeadCommit
        dev_stamp = $DevStamp
        built_at = [DateTime]::UtcNow.ToString('o')
        release = $StageDir
        hot_protocol = $HotProtocol
        dev_build = $true
    }
    $manifestPath = Join-Path $StageDir 'deploy-release.json'
    [IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 6), $Utf8)
    return $stagedExe
}
function Invoke-DevLightSmoke([int]$InstancePort, [string]$HomeDir, [string]$ExpectedCommit, [switch]$CheckClaude) {
    if ($CheckClaude) {
        Invoke-HarnessSmoke $InstancePort $HomeDir $ExpectedCommit -RequireClaudeReady:$true
        return
    }
    # Fast <0.5s smoke: verify /healthz backend_commit + authenticated WS /rpc initialize.
    $nodeCode = @'
import { readFileSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
const [portText, keyFile, expectedCommit] = process.argv.slice(1);
const port = Number(portText);
const timer = setTimeout(() => { console.error('Dev smoke timed out'); process.exit(1); }, 10000);
let ws;
try {
  const res = await fetch(`http://127.0.0.1:${port}/healthz`, { redirect: 'error' });
  if (res.status !== 200) throw new Error(`healthz HTTP ${res.status}`);
  const health = await res.json();
  if (health.ok !== true || health.protocol_major !== 1) throw new Error('Unexpected healthz payload');
  if (expectedCommit && health.backend_commit !== expectedCommit) {
    throw new Error(`backend_commit mismatch: expected ${expectedCommit}, got ${health.backend_commit}`);
  }
  const token = readFileSync(keyFile, 'utf8').trim();
  ws = new WebSocket(`ws://127.0.0.1:${port}/rpc`, {
    protocols: ['harness.rpc.v1'],
    headers: { Authorization: `Bearer ${token}` },
  });
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', () => reject(new Error('WS open failed')), { once: true });
    ws.addEventListener('close', e => reject(new Error(`WS closed (${e.code})`)), { once: true });
  });
  const init = await new Promise((resolve, reject) => {
    ws.addEventListener('message', ev => {
      try {
        const msg = JSON.parse(ev.data);
        if (msg.id !== '1') return;
        if (msg.error) reject(new Error(`RPC error ${msg.error.code}`));
        else resolve(msg.result);
      } catch (e) { reject(e); }
    });
    ws.send(JSON.stringify({
      jsonrpc: '2.0', id: '1', method: 'initialize',
      params: { client: { name: 'hot-dev-smoke', version: '1' }, protocol: { major: 1, min_minor: 0, max_minor: 0 }, client_instance_id: randomUUID() },
    }));
  });
  if (init?.protocol?.major !== 1) throw new Error('Invalid RPC initialize result');
  console.log(`Dev smoke OK: backend_commit=${health.backend_commit} rpc=v${init.protocol.major}`);
} catch (err) {
  console.error(`Dev smoke failed: ${err.message}`);
  process.exit(1);
} finally {
  ws?.close();
  clearTimeout(timer);
}
'@
    & node --input-type=module -e $nodeCode "$InstancePort" (Join-Path $HomeDir 'auth.key') $ExpectedCommit | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Lightweight dev smoke failed (exit $LASTEXITCODE)" }
}
function Remove-OldDevReleases([string]$DevRoot, [string[]]$ProtectedDirs, [int]$KeepCount) {
    if (!(Test-Path -LiteralPath $DevRoot -PathType Container)) { return }
    $protected = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
    foreach ($p in $ProtectedDirs) {
        if ($p) { [void]$protected.Add([IO.Path]::GetFullPath($p).TrimEnd('\','/')) }
    }
    $dirs = @(Get-ChildItem -LiteralPath $DevRoot -Directory | Sort-Object CreationTimeUtc, Name -Descending)
    foreach ($old in @($dirs | Select-Object -Skip $KeepCount)) {
        $full = [IO.Path]::GetFullPath($old.FullName).TrimEnd('\','/')
        if ($protected.Contains($full)) { continue }
        try {
            foreach ($linkRel in @('bridge','runners','scripts','sidecars','web/dist')) {
                $linkPath = Join-Path $full $linkRel
                if (Test-Path -LiteralPath $linkPath) { Remove-JunctionSafe $linkPath }
            }
            [IO.Directory]::Delete($full, $true)
        } catch {
            Log "Could not prune old dev release ${full}: $_"
        }
    }
}

try {
    $totalTimer = [Diagnostics.Stopwatch]::StartNew()
    $headCommit = GitValue @('rev-parse','HEAD')
    $devStamp = Format-DevStamp $headCommit
    $devRoot = Join-Path $ReleaseRoot 'dev'
    $stageDir = Join-Path $devRoot $devStamp

    if ($DryRun) {
        Log 'DRY RUN HOT-DEV: no directories, locks, builds, staging, or keeper commands'
        Log "Stamp=$devStamp (HEAD=$headCommit); port=$Port; home=$HarnessHome; release root=$ReleaseRoot; stage=$stageDir; target=$TargetDir"
        Log "Plan: cargo build --profile hot -p harness-cli --bin harness (HARNESS_BUILD_COMMIT_OVERRIDE=$devStamp) -> ensure bridge/claude/node_modules & web/dist -> stage slim release (harness.exe + junctions: bridge, runners, scripts, web/dist) -> keeper deploy --hot -> lightweight /healthz + RPC initialize smoke (RequireClaudeReady=$([bool]$RequireClaudeReady), SkipSmoke=$([bool]$SkipSmoke))"
        exit 0
    }

    $live = Get-RunningKeeper $StatePath
    $keeper = $live.keeper

    $null = [IO.Directory]::CreateDirectory($HarnessHome)
    $null = [IO.Directory]::CreateDirectory($devRoot)
    $null = [IO.Directory]::CreateDirectory($TargetDir)
    $Locks += LockFile (Join-Path $HarnessHome 'deploy.lock')
    $Locks += LockFile (Join-Path $ReleaseRoot '.deploy.lock')
    Register-HarnessHome $ReleaseRoot $HarnessHome
    $Locks += LockFile (Join-Path $TargetDir '.minar-deploy-build.lock')

    # Ensure runtime deps exist in working tree before staging junctions.
    Install-CachedNodeModules 'bridge-claude' (Join-Path $Repo 'bridge/claude')
    $webDistIndex = Join-Path $Repo 'web/dist/index.html'
    if (!$SkipWebBuild -and ($BuildWeb -or !(Test-Path -LiteralPath $webDistIndex -PathType Leaf))) {
        Install-CachedNodeModules 'web' (Join-Path $Repo 'web')
        Log 'Building web/dist from working tree'
        Native 'npm.cmd' @('--prefix',(Join-Path $Repo 'web'),'run','build')
    }

    # Build directly from current working tree with --profile hot.
    $buildTimer = [Diagnostics.Stopwatch]::StartNew()
    $oldOverride = $env:HARNESS_BUILD_COMMIT_OVERRIDE
    Push-Location $Repo
    try {
        $env:HARNESS_BUILD_COMMIT_OVERRIDE = $devStamp
        Native 'cargo' @('build','--profile','hot','-p','harness-cli','--bin','harness','--target-dir',$TargetDir)
    } finally {
        if ($null -eq $oldOverride) { Remove-Item Env:HARNESS_BUILD_COMMIT_OVERRIDE -ErrorAction SilentlyContinue }
        else { $env:HARNESS_BUILD_COMMIT_OVERRIDE = $oldOverride }
        Pop-Location
    }
    $buildTimer.Stop()

    $builtExe = Join-Path $TargetDir 'hot/harness.exe'
    if (!(Test-Path -LiteralPath $builtExe -PathType Leaf)) { throw "Built binary missing at $builtExe" }

    # Stage slim release directory.
    $stageTimer = [Diagnostics.Stopwatch]::StartNew()
    $reportedCommit = (@(& $builtExe build-commit) | Select-Object -Last 1).Trim()
    if ($LASTEXITCODE -ne 0 -or $reportedCommit -cne $devStamp) {
        throw "Built binary commit mismatch: expected $devStamp, got '$reportedCommit'"
    }
    $protocolRaw = (@(& $builtExe keeper protocol) | Select-Object -Last 1).Trim()
    [uint32]$hotProtocol = 0
    if ($LASTEXITCODE -ne 0 -or ![uint32]::TryParse($protocolRaw, [ref]$hotProtocol) -or $hotProtocol -eq 0) {
        throw "Built binary did not report a positive hot protocol: '$protocolRaw'"
    }
    $null = New-SlimDevStage $Repo $builtExe $stageDir $headCommit $devStamp $hotProtocol
    $stageTimer.Stop()

    if ($StageOnly) {
        $totalTimer.Stop()
        Log ("Staged {0} at {1} in {2:N2}s (build {3:N2}s, stage {4:N2}s); listener unchanged" -f `
            $devStamp, $stageDir, $totalTimer.Elapsed.TotalSeconds, $buildTimer.Elapsed.TotalSeconds, $stageTimer.Elapsed.TotalSeconds)
        exit 0
    }

    # Trigger keeper hot switch (never cold fallback).
    $switchTimer = [Diagnostics.Stopwatch]::StartNew()
    $queued = InvokeKeeper $keeper.exe @('deploy','--hot',$stageDir,'--keeper-ipc',$keeper.endpoint)
    if ($queued.status -ne 'queued' -or !$queued.deploy_id) {
        throw 'Invalid hot queue acknowledgement from keeper'
    }
    Log "Hot-dev deploy $($queued.deploy_id) queued ($devStamp)"
    $terminal = WaitHotResult $keeper $queued.deploy_id
    $verdict = $terminal.status
    if ($verdict.status -ne 'switched') {
        throw "Hot-dev deploy $($queued.deploy_id) $($verdict.status): $($verdict.reason)"
    }
    $switchTimer.Stop()

    # Lightweight smoke (<0.5s): /healthz + RPC initialize (skips heavy Claude self-check by default).
    $smokeTimer = [Diagnostics.Stopwatch]::StartNew()
    if (!$SkipSmoke) {
        Invoke-DevLightSmoke $Port $HarnessHome $devStamp -CheckClaude:$RequireClaudeReady
    }
    $smokeTimer.Stop()

    $afterStatus = InvokeKeeper $keeper.exe @('keeper','status',$keeper.endpoint)
    Remove-OldDevReleases $devRoot @($stageDir, $afterStatus.brain_release, $afterStatus.previous_brain_release) $KeepDevReleases

    $totalTimer.Stop()
    Log ("Hot-dev switched to {0} in {1:N2}s (build {2:N2}s, stage {3:N2}s, switch {4:N2}s, smoke {5:N2}s)" -f `
        $devStamp, $totalTimer.Elapsed.TotalSeconds, $buildTimer.Elapsed.TotalSeconds, `
        $stageTimer.Elapsed.TotalSeconds, $switchTimer.Elapsed.TotalSeconds, $smokeTimer.Elapsed.TotalSeconds)
} catch {
    Log "HOT-DEV FAILED: $($_.Exception.Message)"
    exit 1
} finally {
    foreach ($handle in $Locks) { $handle.Dispose() }
}
