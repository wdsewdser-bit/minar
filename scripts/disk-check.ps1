<#
.SYNOPSIS
    Report D: drive free space and Harness directory sizes; optionally clean recoverable caches.
.DESCRIPTION
    By default, only reports disk usage and warns if D: free space is below WarnThresholdGB.
    With -Clean, removes only recoverable caches:
      - D:\harness-target\debug\incremental and release\incremental
      - All entries inside D:\harness-tmp
      - Old 12-hex release directories in D:\harness-releases, keeping the version currently
        running on -Port (via ExecutablePath) and the latest 2 releases.
    Supports -WhatIf / -Confirm via SupportsShouldProcess.
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [switch]$Clean,
    [double]$WarnThresholdGB = 15,
    [ValidateRange(1, 65535)][int]$Port = 8787,
    [string]$TargetDir = 'D:\harness-target',
    [string]$ReleasesDir = 'D:\harness-releases',
    [string]$TmpDir = 'D:\harness-tmp',
    [string]$RunsDir = 'D:\long4-runs'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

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
    return $protected
}

$drive = [IO.DriveInfo]::new('D')
$freeGB = $drive.AvailableFreeSpace / 1GB
$totalGB = $drive.TotalSize / 1GB
Write-Host ("=== Disk Check: D: Free {0:N2} GB / Total {1:N2} GB (Threshold: {2} GB) ===" -f $freeGB, $totalGB, $WarnThresholdGB)

if ($freeGB -lt $WarnThresholdGB) {
    Write-Host ("=" * 72) -ForegroundColor Red
    Write-Host ("WARNING: D: drive free space is {0:N2} GB (< {1} GB threshold)!" -f $freeGB, $WarnThresholdGB) -ForegroundColor Yellow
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

# 1. harness-target: debug/release incremental directories only
foreach ($profile in @('debug', 'release')) {
    $incPath = Join-Path (Join-Path $TargetDir $profile) 'incremental'
    if (Test-Path -LiteralPath $incPath) {
        $sz = Format-Bytes (Get-DirectorySizeBytes $incPath)
        if ($PSCmdlet.ShouldProcess($incPath, "Remove $profile incremental cache ($sz)")) {
            try { Remove-Item -LiteralPath $incPath -Recurse -Force -ErrorAction Stop } catch { Write-Warning "Skip (cannot remove): $($incPath) — $($_.Exception.Message)" }
        }
    }
}

# 2. harness-tmp: all items inside
if (Test-Path -LiteralPath $TmpDir) {
    foreach ($item in @(Get-ChildItem -LiteralPath $TmpDir -Force)) {
        $sz = if ($item.PSIsContainer) { Format-Bytes (Get-DirectorySizeBytes $item.FullName) } else { Format-Bytes $item.Length }
        if ($PSCmdlet.ShouldProcess($item.FullName, "Remove temporary item ($sz)")) {
            try { Remove-Item -LiteralPath $item.FullName -Recurse -Force -ErrorAction Stop } catch { Write-Warning "Skip (cannot remove): $($item.FullName) — $($_.Exception.Message)" }
        }
    }
}

# 3. harness-releases: keep currently running on $Port + latest 2 releases
if (Test-Path -LiteralPath $ReleasesDir) {
    $protectedDirs = Get-ProtectedReleaseDirs $Port
    $releases = @(Get-ChildItem -LiteralPath $ReleasesDir -Directory -Force |
        Where-Object { $_.Name -match '^[a-f0-9]{12}$' } |
        Sort-Object CreationTimeUtc -Descending)
    $keepLatest = 2
    for ($i = 0; $i -lt $releases.Count; $i++) {
        $rel = $releases[$i]
        $full = [IO.Path]::GetFullPath($rel.FullName).TrimEnd('\', '/')
        $isLatest = $i -lt $keepLatest
        $isRunning = $protectedDirs.Contains($full)
        if ($isLatest -or $isRunning) {
            $reasons = @()
            if ($isRunning) { $reasons += "running on port $Port" }
            if ($isLatest) { $reasons += "latest $keepLatest" }
            Write-Host "Keep release: $full ($($reasons -join ', '))"
            continue
        }
        $sz = Format-Bytes (Get-DirectorySizeBytes $full)
        if ($PSCmdlet.ShouldProcess($full, "Remove old release ($sz)")) {
            try { Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction Stop } catch { Write-Warning "Skip (cannot remove): $($full) — $($_.Exception.Message)" }
        }
    }
}
