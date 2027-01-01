#requires -Version 5.1
<# Unattended Windows deployment. Never deletes releases or restores data automatically. Backs up only database.sqlite (online snapshot) and only when the target release has migrations the live database has not applied (-SkipBackup disables); prunes older deploy backups beyond -Keep (default 1). #>
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true, Position=0)][ValidatePattern('^[0-9a-fA-F]{7,40}$')][string]$Commit,
    [ValidateRange(1,65535)][int]$Port = 8787,
    [switch]$DryRun,
    [switch]$StageOnly,
    [switch]$Rollback,
    [switch]$StagedRollback,
    [switch]$Managed,
    [switch]$Hot,
    [switch]$WebOnly,
    [switch]$AlternateUi,   # opt-in, separately built web-alt/ overlay; stock web remains available
    [switch]$SkipCliInstall,
    [switch]$SkipBackup,   # skip the pre-stop database snapshot even if migrations are pending (rollback to the old DB is then impossible)
    [switch]$Force,
    [switch]$Detached,   # internal: set on the rerun outside the caller's job object
    [ValidateRange(0,3600)][int]$IdleWaitSeconds = 60,
    [string]$HarnessHome = (Join-Path $env:USERPROFILE '.harness'),
    [string]$ReleaseRoot = $env:HARNESS_RELEASE_ROOT,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [ValidateRange(1,10000)][int]$Keep = 1,
    [ValidateRange(10,3600)][int]$SmokeTimeoutSeconds = 90,
    [switch]$RequireClaudeReady = $true,
    [string[]]$LanAddress = @()
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
foreach ($part in @('common','instance','keeper','caches','build','backup','idle','cli')) { . (Join-Path $PSScriptRoot "deploy/lib/$part.ps1") }
# Cold starts must not stay in the caller's job object.
if (!$DryRun -and !$StageOnly -and !$Hot -and !$WebOnly) {
    $detachedExit = Invoke-HarnessOutsideJob $PSCommandPath $PSBoundParameters (Join-Path $HarnessHome 'logs')
    if ($null -ne $detachedExit) { exit $detachedExit }
}
if (!$WebOnly) {
    try {
        & (Join-Path $PSScriptRoot 'disk-check.ps1') -WarnThresholdGB 15 -Port $Port `
            -HarnessHome $HarnessHome -ReleasesDir $ReleaseRoot -TargetDir $TargetDir
    } catch {
        Write-Host "[$([DateTime]::UtcNow.ToString('o'))] WARNING: Disk check failed: $_" -ForegroundColor Yellow
    }
} else {
    . (Join-Path $PSScriptRoot 'deploy/lib/web-only.ps1')
}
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
$Stamp = Get-Date -Format 'yyyyMMddTHHmmssfff'
$RunId = "$Stamp-$Port-$([Guid]::NewGuid().ToString('N').Substring(0,8))"
$Utf8 = New-Object Text.UTF8Encoding($false)
$Backup = $null
$MigrationsPending = $true   # conservative until PlanPreStopBackup proves otherwise
$NewProcess = $null
$Stopped = $false
$CliStartLease = $null
$SwitchTimer = $null
$StopToHealthMs = $null
$Previous = $null
$Target = $null
$Locks = @()
$StatePath = Join-Path $HarnessHome "deploy-state-$Port.json"
$HistoryPath = Join-Path $HarnessHome 'deploy-history.jsonl'
# Default: env var, else reuse the previously deployed addresses.
if (!$PSBoundParameters.ContainsKey('LanAddress')) {
    if ($env:HARNESS_LAN_ADDRESS) { $LanAddress = @($env:HARNESS_LAN_ADDRESS -split ',') }
    elseif (Test-Path -LiteralPath $StatePath) {
        $last = (Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json).current.arguments
        $LanAddress = @([regex]::Matches($last, '--lan-address\s+"?([0-9.]+)') | ForEach-Object { $_.Groups[1].Value })
    }
}
# -File cannot pass arrays; accept comma-separated addresses.
$LanAddress = @($LanAddress -split ',' | Where-Object { $_ })
if (!$PSBoundParameters.ContainsKey('Keep') -and $env:HARNESS_DEPLOY_KEEP_BACKUPS) {
    $parsedKeep = 0
    if (![int]::TryParse($env:HARNESS_DEPLOY_KEEP_BACKUPS, [ref]$parsedKeep) -or $parsedKeep -lt 1 -or $parsedKeep -gt 10000) {
        throw "Invalid HARNESS_DEPLOY_KEEP_BACKUPS '$($env:HARNESS_DEPLOY_KEEP_BACKUPS)': must be an integer between 1 and 10000"
    }
    $Keep = $parsedKeep
}

function Smoke($Running, $Release) {
    Assert-HarnessListener $Running $Port
    foreach ($file in @($Running.stdout,$Running.stderr)) {
        if ($file -and (Test-Path -LiteralPath $file)) {
            $bad = Select-String -LiteralPath $file -Pattern '(?i)\bpanic(?:ked)?\b|\bERROR\b|SDK_UNAVAILABLE_OR_NO_REWIND|claude-bridge unavailable/degraded' | Select-Object -First 1
            if ($bad) { throw "Smoke log failure: $($bad.Line) [$file]" }
        }
    }
    Invoke-HarnessSmoke $Port $HarnessHome (Get-HarnessBuildId $Release) -RequireClaudeReady:$RequireClaudeReady
    Assert-HarnessListener $Running $Port
    Log "Smoke passed: correct PID and clean startup logs"
}
# Ends the script: 0 after a verified switch, 1 for any other verdict of the keeper.
function InvokeHotDeploy($Target, $Owner, $State) {
    $keeper = RunningKeeper $Owner
    if (!$keeper -or !$Owner.brain_id) { throw '-Hot requires a running keeper created by deploy.ps1 -Managed; no cold fallback' }
    if (!$Owner.keeper_writes_deploy_state) {
        throw '-Hot requires a keeper that writes deploy state; cold-start this release once with -Managed. No cold fallback.'
    }
    if (!(HasKeeperProtocol $Target)) { throw 'Staged release is not hot-capable; no cold fallback' }
    if (SameRelease $Owner.descriptor $Target.commit $Target) { throw 'Already current; refusing a redundant hot deploy' }
    $queued = InvokeKeeper $keeper.exe @('deploy','--hot',$Target.release,'--keeper-ipc',$keeper.endpoint)
    if ($queued.status -ne 'queued' -or !$queued.deploy_id) { throw 'Invalid hot queue acknowledgement; no cold fallback' }
    Log "Hot deploy $($queued.deploy_id) queued"
    $terminal = WaitHotResult $keeper $queued.deploy_id
    ConvertTo-Json -InputObject $terminal -Compress -Depth 8 | Write-Output
    $verdict = $terminal.status
    if ($verdict.status -ne 'switched') {
        $message = "Hot deploy $($queued.deploy_id) $($verdict.status): $($verdict.reason); no cold fallback"
        WriteHistory "hot-$($verdict.status)" $message
        Log $message
        exit 1
    }
    Log "Hot deploy $($queued.deploy_id) switched"
    $verified = WaitManagedOwner $State $keeper (Get-Process -Id $keeper.id)
    if (!(SameRelease $verified.descriptor $Target.commit $Target)) {
        throw 'Hot verdict was switched, but the requested release is no longer serving; no cold fallback'
    }
    $running = [pscustomobject]@{id=$verified.brain_id; ticks=$verified.brain_ticks; keeper=$keeper; stdout=$null; stderr=$null}
    AssertHotDeploymentState $verified.descriptor $Owner.descriptor $running
    Smoke $running $Target
    InstallCli $verified.descriptor
    WriteHistory 'hot-switched'
    try { PruneDeploymentCopies } catch { Log "Old copies were not deleted (service is healthy): $_" }
    exit 0
}
function ReadState {
    if (Test-Path -LiteralPath $StatePath) { return Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json }
}
# The mandatory commit is a guard: a rollback has to name the release that is recorded.
function AssertRollbackCommit($Release) {
    if (!$Release) { throw "No previous release recorded for $HarnessHome port $Port" }
    if ($Release.commit -ne $Hash) { throw "Rollback target mismatch: previous commit is $($Release.commit)" }
}
# What this run would do without -DryRun. Changes nothing.
function ShowPlan($State) {
    if ($WebOnly) {
        $ui = if ($AlternateUi) { "alternate web-alt/" } else { "stock web/" }
        Log "DRY RUN WEB ONLY: build committed $ui frontend $Hash; require a serving managed brain on port $Port; no Rust build, restart, history or deploy-state write"
        return
    }
    if ($StageOnly) {
        Log "DRY RUN STAGE: build/reuse ${Hash} in $ReleaseRoot only; no deploy or process action"
        return
    }
    if ($Hot) {
        Log "DRY RUN HOT: stage $Hash; require a running managed keeper; poll its exact verdict; never cold-stop or fall back"
        return
    }
    $stage = Join-Path $ReleaseRoot $Hash.Substring(0,12)
    $planned = $null
    if ($StagedRollback) {
        $planned = ResolveKeeperRelease $Hash $stage $null
    } elseif ($Rollback -and !(RecordedKeeper $State)) {
        $planned = if ($State) { $State.previous } else { $null }
        AssertRollbackCommit $planned
    }
    $plannedBackupRoot = ResolveBackupRoot $HarnessHome
    Log "DRY RUN: no directories, locks, builds, backups, history writes, process starts or stops"
    Log "Commit=$Hash; port=$Port; home=$HarnessHome; backup root=$plannedBackupRoot; release root=$ReleaseRoot"
    Log "Plan: build/reuse (target dir $TargetDir) -> bridge check -> wait for idle -> database-only online SQLite snapshot, only if the target has unapplied migrations (none: skipped; -SkipBackup: skipped) -> recheck idle -> verify/stop owner -> start hidden (--no-open) -> measure stop-to-health -> healthz/session.list/decision.get/cache.keepalive.get smoke -> commit state"
    Log "Failure after stop: restart the previous executable if the migration ledger matches or its read-only preflight accepts the database (no automatic data downgrade). Keep=$Keep; after success older deploy backups of this port are deleted, releases are kept."
    if ($Managed -or (RecordedKeeper $State)) {
        Log 'Managed cold plan: verify current brain and keeper; stop the keeper tree; start managed unless rollback release is cold-only'
    }
    if ($Rollback) {
        if ($planned) { Log "Rollback target=$($planned.release)" }
        else { Log 'Rollback target and mandatory commit guard will use the running keeper status' }
    }
    InstallCli ([pscustomobject]@{exe=$(if ($planned) { $planned.exe } else { Join-Path $stage 'harness.exe' })})
}
# Finds and checks the release that -Rollback goes back to, while the current one still serves.
function PrepareRollback($Owner, $ManagedOwner, $State) {
    if (!$ManagedOwner -and (RecordedKeeper $State)) {
        throw 'Managed keeper is unavailable; cannot verify its previous release. Use an explicit cold target.'
    }
    $release = if ($StagedRollback) {
        ResolveKeeperRelease $Hash (Join-Path $ReleaseRoot $Hash.Substring(0,12)) $null
    } elseif ($ManagedOwner) { $Owner.previous } elseif ($State) { $State.previous } else { $null }
    AssertRollbackCommit $release
    $script:Target = $release   # before the checks: the history names the release that one of them refuses
    AssertReleaseBuild $Hash $release.working_dir
    CheckBridge $release.working_dir
    CheckRollbackTarget $release
}
# Waits until nothing runs, backs the database up if $Target has new migrations, and stops the old release.
# A refusal before $Stopped is set changes nothing. Any failure after that has to end in RestorePrevious.
function StopWhenIdle($Owner, $ManagedOwner, $State) {
    if ($Owner -and $Force) { Log "WARNING: -Force skips busy checks; active work may be interrupted" }
    Wait-DeployIdle $Owner $IdleWaitSeconds
    if (PlanPreStopBackup $Target) {
        $script:Backup = BackupDatabase
        PrepareRecoveryPoint $Backup
        # A new run may have started during the backup.
        Wait-DeployIdle $Owner 0
    }
    if ($ManagedOwner) {
        $now = InspectCurrent $State
        if (!$now -or $now.id -ne $Owner.id -or $now.brain_id -ne $Owner.brain_id -or
            $now.brain_ticks -ne $Owner.brain_ticks -or $now.descriptor.commit -ne $Owner.descriptor.commit) {
            throw 'Keeper ownership or serving release changed during backup; deployment postponed'
        }
    }
    # Set before stopping: even a stop timeout/failure attempts recovery, but never kills an unknown owner.
    $script:Stopped = $true
    $script:SwitchTimer = [Diagnostics.Stopwatch]::StartNew()
    StopOwned $Owner
}
# Starts $Target. Installs and records it only after its smoke test.
function StartTarget($Owner, [bool]$AsManaged) {
    $script:NewProcess = StartRelease $Target -AsManaged:$AsManaged   # RestorePrevious stops it when a later step fails
    $script:NewProcess = WaitReleaseHealth $NewProcess $Target
    $SwitchTimer.Stop()
    if ($Owner) {
        $script:StopToHealthMs = $SwitchTimer.ElapsedMilliseconds
        Log "Stop-to-health: ${StopToHealthMs} ms (smoke follows)"
    } else { Log "Start-to-health (no previous listener): $($SwitchTimer.ElapsedMilliseconds) ms" }
    Smoke $NewProcess $Target
    InstallCli $Target
    SaveDeployment $Target $NextPrevious $NewProcess
}
# After a failed switch: starts the previous release again. Never restores the database.
function RestorePrevious([string]$Reason) {
    try {
        if ($NewProcess) { StopOwned $NewProcess }
        if (!$Previous) {
            WriteHistory 'no-previous-release' 'First deployment failed; no prior executable to restart'
            return
        }
        AssertAutoRollbackSchema $Backup
        Log "Automatic rollback: $($Previous.release); reason: $Reason"
        $restoreManaged = [bool]($wasManaged -and (HasKeeperProtocol $Previous))
        $restored = StartRelease $Previous -AsManaged:$restoreManaged
        try {
            $restored = WaitReleaseHealth $restored $Previous
            $RequireClaudeReady = $false # Fallback can predate the strict smoke contract.
            Smoke $restored $Previous
        } catch {
            StopOwned $restored
            throw
        }
        InstallCli $Previous
        # Preserve the old previous slot; failed target never becomes a valid rollback target.
        SaveDeployment $Previous $RecoveryPrevious $restored
        WriteHistory 'auto-rollback-ok' $Reason
        try { CompleteRecoveryPoint $Backup; PruneDeploymentCopies } catch { Log "Retention failed (rollback is healthy): $_" }
    } catch {
        Log "AUTOMATIC ROLLBACK FAILED: $_"
        if (!$Backup -and $Previous) {
            Log "No pre-deployment database backup exists for this run (no pending migration, or -SkipBackup). The database schema was not changed by a pending migration unless -SkipBackup hid one; investigate the failure and restart the previous release $($Previous.release) against the current data. Older backups under the backup root are NOT a substitute for later writes."
        }
        if ($Backup -and $Previous) {
            Log "If the previous release cannot open the migrated DB, restore the database from the pre-deployment backup (docs/operations/recovery.md):"
            Log "1. Stop the keeper and every writer. Preserve the complete current $HarnessHome/data including database.sqlite-wal and -shm."
            Log "2. In a separate copy of the home, restore $Backup/pre-stop/data/database.sqlite to data/database.sqlite without stale WAL/SHM. Verify integrity and reconcile writes since the snapshot."
            Log "3. After verifying the copy and approving recovery, move the original data aside, install the verified data and restart the previous release $($Previous.release). Do not overwrite later writes."
        }
        try { WriteHistory 'auto-rollback-failed' "$Reason; recovery: $_" } catch { Log "WriteHistory write failed: $_" }
    }
}

try {
    if ($AlternateUi -and !$WebOnly) { throw '-AlternateUi requires -WebOnly; it does not change the immutable release' }
    if ($WebOnly -and ($StageOnly -or $Hot -or $Rollback -or $Managed -or $Force)) {
        throw '-WebOnly cannot be combined with -StageOnly, -Hot, -Rollback, -Managed or -Force'
    }
    if ($StageOnly -and ($Force -or $Rollback -or $Managed -or $Hot)) { throw '-StageOnly cannot be combined with -Force or -Rollback, -Managed or -Hot' }
    if ($Hot -and ($Force -or $Rollback -or $Managed)) { throw '-Hot cannot be combined with -Force, -Rollback or -Managed' }
    $Hash = GitValue @('rev-parse','--verify',"$Commit^{commit}")
    $Commit = $Hash
    if ($StagedRollback -and !$Rollback) { throw '-StagedRollback requires -Rollback' }
    if ($DryRun) { ShowPlan (ReadState); exit 0 }
    New-Item -ItemType Directory -Path $HarnessHome,$ReleaseRoot,(Join-Path $HarnessHome 'logs') -Force | Out-Null
    if (!$StageOnly -and !$Hot -and !$WebOnly) { $BackupRoot = ResolveBackupRoot $HarnessHome -CreateIfMissing }
    # Serialize across ports in the same home and across homes sharing build/release storage.
    $Locks += LockFile (Join-Path $HarnessHome 'deploy.lock')
    $Locks += LockFile (Join-Path $ReleaseRoot '.deploy.lock')
    Register-HarnessHome $ReleaseRoot $HarnessHome
    $state = ReadState   # only now: another deployment can change it until the locks are held
    if ($WebOnly) {
        Publish-WebOnly $Hash (InspectCurrent $state) -Alternate:$AlternateUi
        exit 0
    }
    if (!$Rollback) {
        $Target = [pscustomobject]@{release=(Join-Path $ReleaseRoot $Hash.Substring(0,12))}   # for the history of a failed build
        $Target = BuildRelease $Hash
    }
    if ($StageOnly) { Log "Staged $($Target.commit) at $($Target.release); listener unchanged"; exit 0 }
    $owner = InspectCurrent $state
    $managedOwner = RunningKeeper $owner
    if ($Hot) { InvokeHotDeploy $Target $owner $state }
    $CliStartLease = AcquireCliStartLease (Join-Path $HarnessHome "cli-start-$Port.lock")
    if ($Rollback) { PrepareRollback $owner $managedOwner $state }
    $wasManaged = [bool]($managedOwner -or (!$owner -and (RecordedKeeper $state)))
    $asManaged = [bool]($Managed -or $wasManaged)
    if ($asManaged -and !(HasKeeperProtocol $Target)) {
        if (!$Rollback -and ($managedOwner -or $Managed)) { throw 'Managed deployment requires a staged release with a keeper protocol' }
        Log 'Recovery target is cold-only; starting ordinary serve'
        $asManaged = $false
    }
    $slots = PlanColdSlots $owner $state $Target $wasManaged $asManaged -ExplicitManaged:$Managed
    $Previous = $slots.restart
    $NextPrevious = $slots.previous
    $RecoveryPrevious = $slots.recoveryPrevious
    if ($Previous) {
        if (!(Test-Path -LiteralPath $Previous.exe)) { throw 'Previous executable missing: cannot guarantee rollback' }
        AssertReleaseBuild $Previous.commit $Previous.working_dir
        CheckBridge $Previous.working_dir
    }
    StopWhenIdle $owner $managedOwner $state
    StartTarget $owner $asManaged
    WriteHistory $(if ($Rollback) {'rollback-ok'} else {'deploy-ok'})
    try { CompleteRecoveryPoint $Backup; PruneDeploymentCopies; Retention } catch { Log "Retention failed (service is healthy): $_" }
} catch {
    $reason = $_.Exception.Message
    Log "FAILED: $reason"
    if (!$DryRun -and !$WebOnly -and (Test-Path -LiteralPath $HarnessHome)) {
        try { WriteHistory 'failed' $reason } catch { Log "WriteHistory write failed: $_" }
    }
    if ($Stopped) { RestorePrevious $reason }
    exit 1
} finally {
    if (!$Stopped -and $Backup) {
        # Refused after snapshot but before any stop: no migration was possible.
        try { [IO.File]::Delete((Join-Path $Backup 'RECOVERY_REQUIRED')) } catch { Log "Snapshot remains protected: $_" }
    }
    ReleaseCliStartLease $CliStartLease
    foreach ($handle in $Locks) { $handle.Dispose() }
}
