<#
.SYNOPSIS
    Report target drive free space and Harness directory sizes; optionally clean recoverable caches.
.DESCRIPTION
    By default, only reports disk usage and warns if target drive free space is below WarnThresholdGB.
    With -Clean, removes only recoverable caches:
      - TargetDir\debug\incremental and release\incremental
      - All entries inside TmpDir (dedicated disposable directory only)
      - Old 12-hex release directories in ReleasesDir, keeping the version currently
        running on -Port, deployment and keeper references, and the latest -KeepLatest releases.
    Supports -WhatIf / -Confirm via SupportsShouldProcess.
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [switch]$Clean,
    [switch]$ReleasesOnly,
    [ValidateRange(0,10000)][int]$KeepLatest = 2,
    [string]$HarnessHome = $env:HARNESS_HOME,
    [double]$WarnThresholdGB = 15,
    [ValidateRange(1, 65535)][int]$Port = 8787,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [string]$ReleasesDir = $env:HARNESS_RELEASE_ROOT,
    [string]$TmpDir = $env:HARNESS_TMP_ROOT,
    [string]$RunsDir = $env:HARNESS_RUNS_ROOT
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (!$HarnessHome) { $HarnessHome = Join-Path $env:USERPROFILE '.harness' }
if (!$ReleasesDir) { $ReleasesDir = Join-Path $HarnessHome 'releases' }
if (!$TargetDir) { $TargetDir = Join-Path $ReleasesDir '.cargo-target' }
if (!$TmpDir) { $TmpDir = Join-Path $HarnessHome 'tmp' }
if (!$RunsDir) { $RunsDir = Join-Path $HarnessHome 'runs' }

function Get-DirectorySizeBytes([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { return [long]0 }
    [long]$total = 0
    $stack = New-Object System.Collections.Generic.Stack[IO.DirectoryInfo]
    $stack.Push((New-Object IO.DirectoryInfo($Path)))
    while ($stack.Count -gt 0) {
        $dir = $stack.Pop()
        try {
            foreach ($file in $dir.EnumerateFiles()) {
                $total += $file.Length
            }
            foreach ($sub in $dir.EnumerateDirectories()) {
                if (($sub.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0) {
                    $stack.Push($sub)
                }
            }
        } catch {
            # Skip inaccessible entries during size reporting.
        }
    }
    return $total
}

function Format-Bytes([long]$Bytes) {
    if ($Bytes -ge 1GB) { return ('{0:N2} GB' -f ($Bytes / 1GB)) }
    if ($Bytes -ge 1MB) { return ('{0:N2} MB' -f ($Bytes / 1MB)) }
    if ($Bytes -ge 1KB) { return ('{0:N2} KB' -f ($Bytes / 1KB)) }
    return "$Bytes B"
}

function Report-Root([string]$RootPath) {
    if (!(Test-Path -LiteralPath $RootPath)) {
        Write-Host "[$RootPath] (not found)"
        return
    }
    $subDirs = @(Get-ChildItem -LiteralPath $RootPath -Directory -Force -ErrorAction SilentlyContinue)
    $rows = foreach ($d in $subDirs) {
        $sz = Get-DirectorySizeBytes $d.FullName
        [pscustomobject]@{ Name = $d.Name; Bytes = $sz; Size = (Format-Bytes $sz) }
    }
    $rootFilesSize = [long]0
    foreach ($f in (Get-ChildItem -LiteralPath $RootPath -File -Force -ErrorAction SilentlyContinue)) {
        $rootFilesSize += $f.Length
    }
    $subTotal = [long]0
    foreach ($r in $rows) { $subTotal += $r.Bytes }
    $total = $subTotal + $rootFilesSize
    Write-Host "[$RootPath] Total: $(Format-Bytes $total) ($($subDirs.Count) subdirs)"
    foreach ($r in ($rows | Sort-Object Bytes -Descending)) {
        Write-Host ("  {0,-44} {1,12}" -f $r.Name, $r.Size)
    }
}

function Get-ProtectedReleaseDirs([int]$ListenPort) {
    $protected = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
    $pids = @(Get-NetTCPConnection -State Listen -LocalPort $ListenPort -ErrorAction SilentlyContinue |
        Select-Object -ExpandProperty OwningProcess -Unique)
    foreach ($ownerPid in $pids) {
        $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$ownerPid" -ErrorAction SilentlyContinue
        if (!$proc -or !$proc.ExecutablePath) {
            throw "Port $ListenPort is listening (PID $ownerPid) but ExecutablePath could not be inspected; refusing to clean releases."
        }
        $dir = [IO.Path]::GetFullPath((Split-Path $proc.ExecutablePath -Parent)).TrimEnd('\', '/')
        [void]$protected.Add($dir)
    }
    return ,$protected
}

function Add-ReleaseReference($References, [string]$Path, [string]$Role) {
    if (!$Path) { return }
    $key = [IO.Path]::GetFullPath($Path).TrimEnd('\','/')
    if (!$References.ContainsKey($key)) { $References[$key] = @() }
    if ($References[$key] -notcontains $Role) { $References[$key] += $Role }
}

function Add-RecordedReleases($References, $Record, [string]$Source) {
    foreach ($field in @('current','previous','keeper')) {
        if (!$Record.PSObject.Properties[$field] -or !$Record.$field) { continue }
        $desc = $Record.$field
        $role = if ($field -eq 'previous') { 'rollback' } else { $field }
        if ($desc.PSObject.Properties['release']) {
            Add-ReleaseReference $References $desc.release "$Source $role"
        }
        if ($desc.PSObject.Properties['exe'] -and $desc.exe) {
            Add-ReleaseReference $References (Split-Path -Parent $desc.exe) "$Source $role"
        }
    }
    foreach ($field in @('brain_release','last_brain_release','previous_brain_release')) {
        if ($Record.PSObject.Properties[$field]) { Add-ReleaseReference $References $Record.$field "$Source $field" }
    }
}

function Get-ReleasePlan($Releases, $References, [int]$Keep) {
    $index = 0
    foreach ($rel in @($Releases | Sort-Object CreationTimeUtc,Name -Descending)) {
        $full = [IO.Path]::GetFullPath($rel.FullName).TrimEnd('\','/')
        $reasons = @()
        if ($References.ContainsKey($full)) { $reasons += $References[$full] }
        if ($index++ -lt $Keep) { $reasons += "latest $Keep" }
        if ($rel.Attributes -band [IO.FileAttributes]::ReparsePoint) { $reasons += 'link' }
        [pscustomobject]@{Path=$full; Eligible=($reasons.Count -eq 0); Reasons=($reasons -join ', ')}
    }
}

function Get-ReleaseReferences {
    $refs = @{}
    foreach ($path in (Get-ProtectedReleaseDirs $Port)) { Add-ReleaseReference $refs $path "listener $Port" }
    # Homes may host more than one port, all sharing the same release root.
    if (Test-Path -LiteralPath $HarnessHome) {
        foreach ($file in (Get-ChildItem -LiteralPath $HarnessHome -File -Filter 'deploy-state-*.json')) {
            $state = Get-Content -Raw -Encoding UTF8 -LiteralPath $file.FullName | ConvertFrom-Json
            Add-RecordedReleases $refs $state $file.BaseName
            if (!$state.PSObject.Properties['keeper'] -or !$state.keeper) { continue }
            $k = $state.keeper
            Add-RecordedReleases $refs $k 'keeper'
            $proc = Get-Process -Id $k.id -ErrorAction SilentlyContinue
            if (!$proc) { continue }
            if ($proc.Path -ine $k.exe -or $proc.StartTime.ToUniversalTime().Ticks -ne $k.ticks) {
                throw 'Keeper identity mismatch; refusing release cleanup'
            }
            $status = & $proc.Path keeper status $k.endpoint | ConvertFrom-Json
            if ($LASTEXITCODE -ne 0 -or !$status.ok -or $status.keeper_pid -ne $k.id -or $status.deployment_in_progress) {
                throw 'Keeper unavailable or switching; refusing release cleanup'
            }
            Add-RecordedReleases $refs $status 'keeper'
        }
    }
    return $refs
}

if (!$ReleasesOnly) {
$drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot([IO.Path]::GetFullPath($TargetDir)))
$freeGB = $drive.AvailableFreeSpace / 1GB
$totalGB = $drive.TotalSize / 1GB
Write-Host ("=== Disk Check: $($drive.Name) Free {0:N2} GB / Total {1:N2} GB (Threshold: {2} GB) ===" -f $freeGB, $totalGB, $WarnThresholdGB)

if ($freeGB -lt $WarnThresholdGB) {
    Write-Host ("=" * 72) -ForegroundColor Red
    Write-Host ("WARNING: $($drive.Name) drive free space is {0:N2} GB (< {1} GB threshold)!" -f $freeGB, $WarnThresholdGB) -ForegroundColor Yellow
    Write-Host "Consider running: powershell -File scripts/disk-check.ps1 -Clean -WhatIf" -ForegroundColor Yellow
    Write-Host ("=" * 72) -ForegroundColor Red
}

foreach ($root in @($TargetDir, $ReleasesDir, $TmpDir, $RunsDir)) {
    Report-Root $root
}

if (!$Clean) {
    return
}

Write-Host "=== Clean Mode (Port $Port protected) ==="

# 1. TargetDir: debug/release incremental directories only
foreach ($profile in @('debug', 'release')) {
    $incPath = Join-Path (Join-Path $TargetDir $profile) 'incremental'
    if (Test-Path -LiteralPath $incPath) {
        $sz = Format-Bytes (Get-DirectorySizeBytes $incPath)
        if ($PSCmdlet.ShouldProcess($incPath, "Remove $profile incremental cache ($sz)")) {
            try { Remove-Item -LiteralPath $incPath -Recurse -Force -ErrorAction Stop } catch { Write-Warning "Skip (cannot remove): $($incPath) — $($_.Exception.Message)" }
        }
    }
}

# 2. TmpDir: all items inside
if (Test-Path -LiteralPath $TmpDir) {
    foreach ($item in @(Get-ChildItem -LiteralPath $TmpDir -Force)) {
        $sz = if ($item.PSIsContainer) { Format-Bytes (Get-DirectorySizeBytes $item.FullName) } else { Format-Bytes $item.Length }
        if ($PSCmdlet.ShouldProcess($item.FullName, "Remove temporary item ($sz)")) {
            try { Remove-Item -LiteralPath $item.FullName -Recurse -Force -ErrorAction Stop } catch { Write-Warning "Skip (cannot remove): $($item.FullName) — $($_.Exception.Message)" }
        }
    }
}

}

# 3. Only 12-hex staged releases. Serialize planning and deletion with deploy.ps1.
if (Test-Path -LiteralPath $ReleasesDir) {
    $lock = $null
    try {
        if ($Clean -and !$WhatIfPreference) {
            $lock = [IO.File]::Open((Join-Path $ReleasesDir '.deploy.lock'), 'OpenOrCreate','ReadWrite','None')
        }
        $refs = Get-ReleaseReferences
        $releases = @(Get-ChildItem -LiteralPath $ReleasesDir -Directory -Force | Where-Object Name -match '^[a-f0-9]{12}$')
        foreach ($item in (Get-ReleasePlan $releases $refs $KeepLatest)) {
            if (!$item.Eligible) { Write-Host "Keep release: $($item.Path) ($($item.Reasons))"; continue }
            Write-Host "Eligible: $($item.Path)"
            if ($Clean -and $PSCmdlet.ShouldProcess($item.Path, 'Remove old release')) {
                try {
                    Remove-Item -LiteralPath $item.Path -Recurse -Force -ErrorAction Stop
                } catch {
                    Write-Warning "Skip (cannot remove): $($item.Path) - $($_.Exception.Message)"
                }
            }
        }
    } finally { if ($lock) { $lock.Dispose() } }
}
