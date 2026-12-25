function ResolveBackupRoot([string]$HomePath, [string]$ConfiguredRoot = $env:HARNESS_DEPLOY_BACKUP_ROOT, [switch]$CreateIfMissing) {
    $candidate = if ($ConfiguredRoot -and $ConfiguredRoot.Trim()) { $ConfiguredRoot.Trim() } else { Join-Path $HomePath 'backups' }
    $candidate = [IO.Path]::GetFullPath($candidate)
    $rootPath = [IO.Path]::GetPathRoot($candidate)
    $driveAvailable = $false
    try {
        if ($rootPath -match '^[A-Za-z]:\\?$') {
            $driveAvailable = ([IO.DriveInfo]::new($rootPath)).IsReady
        } elseif ($rootPath) {
            $driveAvailable = Test-Path -LiteralPath $rootPath
        }
    } catch {
        $driveAvailable = $false
    }
    if (!$driveAvailable) {
        Log "WARNING: Backup root '$candidate' (drive '$rootPath') is unavailable; falling back to '$HomePath'"
        $candidate = $HomePath
    }
    if ($CreateIfMissing -and !(Test-Path -LiteralPath $candidate)) {
        try {
            New-Item -ItemType Directory -Path $candidate -Force | Out-Null
        } catch {
            if ($candidate -ne $HomePath) {
                Log "WARNING: Failed to create backup root '$candidate' ($_); falling back to '$HomePath'"
                $candidate = $HomePath
                if (!(Test-Path -LiteralPath $candidate)) {
                    New-Item -ItemType Directory -Path $candidate -Force | Out-Null
                }
            } else {
                throw
            }
        }
    }
    return $candidate
}
function AssertBackupDiskSpace([string]$HomePath, [string]$TargetBackupRoot = $HomePath, [object]$AvailableBytesOverride = $null) {
    # Only database.sqlite (plus its WAL, which the online snapshot folds in) is copied; attachments and blobs are not.
    [long]$sourceBytes = 0
    foreach ($name in @('database.sqlite', 'database.sqlite-wal')) {
        $f = Join-Path (Join-Path $HomePath 'data') $name
        if (Test-Path -LiteralPath $f -PathType Leaf) { $sourceBytes += (Get-Item -LiteralPath $f).Length }
    }
    [long]$requiredBytes = [long][Math]::Ceiling($sourceBytes * 1.2)
    $rootPath = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($TargetBackupRoot))
    [long]$freeBytes = if ($null -ne $AvailableBytesOverride) {
        [long]$AvailableBytesOverride
    } else {
        ([IO.DriveInfo]::new($rootPath)).AvailableFreeSpace
    }
    Log ("Pre-stop backup space check on {0} (backup root {1}): database={2}, required(1.2x)={3}, available={4}" -f $rootPath, $TargetBackupRoot, (FormatByteSize $sourceBytes), (FormatByteSize $requiredBytes), (FormatByteSize $freeBytes))
    if ($freeBytes -lt $requiredBytes) {
        $enMsg = "Insufficient disk space on {0} for pre-stop backup: required {1} (database {2} * 1.2), available {3}. Clean up old backups under {4} or free disk space before deploying."
        $cnMsg = '备份所在盘 {0} 可用空间不足：预计需要 {1}（源数据 {2} 的 1.2 倍），当前可用 {3}。请先清理 {4} 下的旧备份或释放磁盘空间后再部署。'
        throw (("$enMsg / $cnMsg") -f $rootPath, (FormatByteSize $requiredBytes), (FormatByteSize $sourceBytes), (FormatByteSize $freeBytes), $TargetBackupRoot)
    }
}
function CopySnapshot([string]$Destination) {
    # Database only (online SQLite snapshot, verified with quick_check); no attachments/blobs/config.
    Native 'node' @((Join-Path $PSScriptRoot '../../deploy-snapshot.mjs'),$HarnessHome,$Destination,'--db-only')
}
# Decide whether the pre-stop database backup is needed. True when the target release ships migrations
# that the live database has not applied, or when that cannot be determined (conservative).
function PlanPreStopBackup($Desc) {
    $script:MigrationsPending = $true
    $live = Join-Path $HarnessHome 'data/database.sqlite'
    if (!(Test-Path -LiteralPath $live -PathType Leaf)) {
        $script:MigrationsPending = $false
        Log 'No live database.sqlite yet: nothing to back up'
        return $false
    }
    $pending = $null
    try {
        $dir = Join-Path $Desc.working_dir 'crates/store/migrations'
        $raw = & node (Join-Path $PSScriptRoot '../../deploy-pending-migrations.mjs') $live $dir
        if ($LASTEXITCODE -ne 0) { throw "migration check failed: $raw" }
        $pending = @((($raw | Select-Object -Last 1) | ConvertFrom-Json).pending)
    } catch {
        Log "WARNING: cannot determine pending migrations ($_); backing up conservatively"
    }
    if ($null -eq $pending) { $needed = $true }
    elseif ($pending.Count -eq 0) { $needed = $false; $script:MigrationsPending = $false }
    else { $needed = $true; Log "Target release has $($pending.Count) migration(s) not yet applied to the live database: $($pending -join ', ')" }
    if ($SkipBackup) {
        if ($needed) { Log 'WARNING: -SkipBackup given although a backup is needed; the old release may be unable to open the migrated database and there will be no pre-deployment database to restore' }
        else { Log 'Pre-stop database backup skipped (-SkipBackup)' }
        return $false
    }
    if (!$needed) { Log 'No new migrations to run: pre-stop database backup skipped' }
    return $needed
}
# Returns the directory of a new backup. Nothing is left of a backup that fails.
function BackupDatabase {
    AssertBackupDiskSpace $HarnessHome $BackupRoot
    $directory = Join-Path $BackupRoot "backup-pre-$Stamp-$($Hash.Substring(0,12))-$RunId"
    Log "Pre-stop backup: $directory/pre-stop/data/database.sqlite (online SQLite snapshot, database only)"
    try {
        CopySnapshot (Join-Path $directory 'pre-stop')
        JsonWrite (Join-Path $directory 'deployment.json') ([ordered]@{time=[DateTime]::UtcNow.ToString('o'); target=$Target; previous=$Previous; port=$Port})
    } catch {
        if (Test-Path -LiteralPath $directory) {
            try {
                [IO.Directory]::Delete($directory, $true)
                Log "Cleaned up incomplete backup directory: $directory"
            } catch {
                Log "WARNING: Failed to clean up incomplete backup directory ${directory}: $_"
            }
        }
        throw
    }
    return $directory
}
# Run on the still-serving instance for an explicit downgrade. Older cold-only
# releases lack this read-only command; a missing default config is valid for serve.
function CheckRollbackTarget($Desc) {
    $data = Join-Path $HarnessHome 'data'
    $config = Join-Path $HarnessHome 'config.json'
    if (!(Test-Path -LiteralPath (Join-Path $data 'database.sqlite'))) { return }
    if (!(HasKeeperProtocol $Desc)) {
        Log 'WARNING: cold-only rollback release has no read-only preflight; DB compatibility is unverified (no snapshot will be restored)'
        return
    }
    if (!(Test-Path -LiteralPath $config)) {
        Log 'WARNING: preflight requires config.json, but cold serve can use its in-memory defaults; DB compatibility is unverified (no snapshot will be restored)'
        return
    }
    try { Native $Desc.exe @('keeper','preflight',$Desc.release,$data,$config) }
    catch { throw "Rollback target refused read-only preflight; no process stopped or data restored. $_" }
}
# Pin before the candidate can touch data. Leave unresolved failures pinned
# until an operator has reconciled any newer writes (docs/deploy-recovery.md).
function PrepareRecoveryPoint([string]$Snapshot) {
    $before = Join-Path $Snapshot 'pre-stop/data/database.sqlite'
    if (!(Test-Path -LiteralPath $before -PathType Leaf)) {
        if (Test-Path -LiteralPath (Join-Path $HarnessHome 'data/database.sqlite')) {
            throw 'Missing pre-migration SQLite snapshot; no process stopped'
        }
        return
    }
    $info = & node (Join-Path $Repo 'scripts/deploy-db-check.mjs') $before
    if ($LASTEXITCODE -ne 0) { throw 'Cannot inspect pre-stop database; no process stopped' }
    $db = $info | ConvertFrom-Json
    Log "Snapshot: $($db.bytes) bytes, schema $($db.version)"
    [IO.File]::WriteAllText((Join-Path $Snapshot 'RECOVERY_REQUIRED'), 'See docs/deploy-recovery.md before removing this marker.')
}
function CompleteRecoveryPoint([string]$Snapshot) {
    if (!$Snapshot) { return }   # no backup was taken for this run
    $pin = Join-Path $Snapshot 'RECOVERY_REQUIRED'
    if (!(Test-Path -LiteralPath $pin)) { return }
    $before = Join-Path $Snapshot 'pre-stop/data/database.sqlite'
    $live = Join-Path $HarnessHome 'data/database.sqlite'
    $null = & node (Join-Path $Repo 'scripts/deploy-rollback-schema.mjs') $before $live
    if ($LASTEXITCODE -eq 0) { [IO.File]::Delete($pin) }
    elseif ($LASTEXITCODE -eq 2) {
        # Preserve the most recent pre-migration snapshot beyond -Keep.
        [IO.File]::Move($pin, (Join-Path $Snapshot 'PRE_MIGRATION'))
    } else {
        Log 'Could not verify both ledgers. Keeping this snapshot and any earlier pre-migration snapshot protected.'
    }
}
function AssertAutoRollbackSchema([string]$Snapshot) {
    $live = Join-Path $HarnessHome 'data/database.sqlite'
    if ($Snapshot) {
        $before = Join-Path $Snapshot 'pre-stop/data/database.sqlite'
        try {
            $reason = & node (Join-Path $Repo 'scripts/deploy-rollback-schema.mjs') $before $live
            if ($LASTEXITCODE -eq 0) { return }
        } catch { $reason = $_.Exception.Message }
    } else {
        # No snapshot: either no migration was pending (schema unchanged) or the backup was skipped/unavailable.
        if (!$MigrationsPending) { Log 'No pre-stop backup and no pending migration: schema unchanged, rollback target can use the database'; return }
        $reason = 'no pre-stop backup to compare migration ledgers'
    }
    # A different ledger is not necessarily incompatible. Only the previous
    # binary can certify its own schema; never probe by starting a live writer.
    if ($Previous.PSObject.Properties['exe'] -and (Test-Path -LiteralPath $Previous.exe -PathType Leaf)) {
        try {
            Native $Previous.exe @('keeper','preflight',$Previous.release,(Join-Path $HarnessHome 'data'),(Join-Path $HarnessHome 'config.json'))
            Log 'Previous executable accepted the migrated database in read-only preflight'
            return
        } catch { $reason = "$reason; previous preflight: $_" }
    }
    throw "Manual recovery required: cannot verify that the prior release can use the current schema ($reason). Current data left intact; do NOT restore the pre-stop snapshot over later writes. Backup: $(if ($Snapshot) {$Snapshot} else {'(none taken)'})"
}
# The release and state.previous are the real rollback target. Keep only one
# extra predecessor per file; retry any occupied Windows binaries next time.
function PrunePreviousCopies([string]$Path) {
    $leaf = [IO.Path]::GetFileName($Path)
    # harness-service.ps1 marks its run IDs with "service-".
    $pattern = '^' + [regex]::Escape($leaf) + '\.(?:service-)?(?<stamp>\d{8}T\d{9})-\d+-[0-9a-f]{8}\.[0-9a-f]{32}\.previous$'
    $copies = @(Get-ChildItem -LiteralPath (Split-Path -Parent $Path) -File -Filter "$leaf.*.previous" |
        Where-Object Name -match $pattern | Sort-Object { [regex]::Match($_.Name, $pattern).Groups['stamp'].Value } -Descending)
    foreach ($old in @($copies | Select-Object -Skip 1)) {
        try { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop }
        catch { Log "  could not delete $($old.FullName); will retry after next deployment: $_" }
    }
}
function PruneDeploymentCopies {
    PrunePreviousCopies $StatePath
    if (!$SkipCliInstall) { PrunePreviousCopies (Join-Path $env:USERPROFILE '.harness/bin/harness.exe') }
}
function Retention {
    # Only this port's script-generated backups are pruned; other names (manual, other ports) stay.
    $pattern = "^backup-pre-\d{8}T\d{9}-[0-9a-f]{12}-\d{8}T\d{9}-$Port-[0-9a-f]{8}$"
    $dirsToPrune = New-Object 'System.Collections.Generic.List[string]'
    $dirsToPrune.Add([IO.Path]::GetFullPath($BackupRoot).TrimEnd('\','/'))
    $normalizedHome = [IO.Path]::GetFullPath($HarnessHome).TrimEnd('\','/')
    if ($dirsToPrune -notcontains $normalizedHome) { $dirsToPrune.Add($normalizedHome) }
    Log "Retention: keep newest $Keep database backup(s) for port $Port; delete older ones (a new backup must have succeeded and the deployment is healthy)"
    foreach ($dirPath in $dirsToPrune) {
        if (!(Test-Path -LiteralPath $dirPath)) { continue }
        $backups = @(Get-ChildItem -LiteralPath $dirPath -Directory -Filter 'backup-pre-*' | Where-Object Name -match $pattern | Sort-Object Name -Descending)
        $lastMigration = $backups | Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'PRE_MIGRATION') } | Select-Object -First 1
        foreach ($old in @($backups | Select-Object -Skip $Keep)) {
            if (($lastMigration -and $old.FullName -eq $lastMigration.FullName) -or
                (Test-Path -LiteralPath (Join-Path $old.FullName 'RECOVERY_REQUIRED'))) {
                Log "  protected recovery snapshot: $($old.FullName)"
                continue
            }
            try {
                # .NET recursive delete removes junctions themselves without following them.
                [IO.Directory]::Delete($old.FullName, $true)
                Log "  deleted $($old.FullName)"
            } catch { Log "  could not delete $($old.FullName): $_" }
        }
    }
    $releases = @(Get-ChildItem -LiteralPath $ReleaseRoot -Directory | Where-Object Name -match '^[a-f0-9]{12}$' | Sort-Object CreationTimeUtc -Descending)
    Log "Retention: keep newest $Keep releases; older entries listed only (never deleted):"
    $releases | Select-Object -Skip $Keep | ForEach-Object { Log "  $($_.FullName)" }
}
