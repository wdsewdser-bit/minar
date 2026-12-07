#requires -Version 5.1
<# Unattended Windows deployment. Never deletes releases or restores data automatically; prunes old deploy backups beyond -Keep. #>
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true, Position=0)][ValidatePattern('^[0-9a-fA-F]{7,40}$')][string]$Commit,
    [ValidateRange(1,65535)][int]$Port = 8787,
    [switch]$DryRun,
    [switch]$StageOnly,
    [switch]$Rollback,
    [switch]$Force,
    [ValidateRange(0,3600)][int]$IdleWaitSeconds = 60,
    [string]$HarnessHome = (Join-Path $env:USERPROFILE '.harness'),
    [string]$ReleaseRoot = 'D:\harness-releases',
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [ValidateRange(1,10000)][int]$Keep = 2,
    [ValidateRange(10,600)][int]$SmokeTimeoutSeconds = 90,
    [string[]]$LanAddress = @()
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'instance-tools.ps1')
try {
    & (Join-Path $PSScriptRoot 'disk-check.ps1') -WarnThresholdGB 15 -Port $Port
} catch {
    Write-Host "[$([DateTime]::UtcNow.ToString('o'))] WARNING: Disk check failed: $_" -ForegroundColor Yellow
}
$env:GIT_TERMINAL_PROMPT = '0'
$env:npm_config_yes = 'true'
$env:npm_config_audit = 'false'
$env:npm_config_fund = 'false'
$Repo = Split-Path $PSScriptRoot -Parent
$HarnessHome = [IO.Path]::GetFullPath($HarnessHome)
$ReleaseRoot = [IO.Path]::GetFullPath($ReleaseRoot)
if (!$TargetDir) { $TargetDir = Join-Path $ReleaseRoot '.cargo-target' }
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
$Stamp = Get-Date -Format 'yyyyMMddTHHmmssfff'
$RunId = "$Stamp-$Port-$([Guid]::NewGuid().ToString('N').Substring(0,8))"
$Utf8 = New-Object Text.UTF8Encoding($false)
$Backup = $null
$NewProcess = $null
$Stopped = $false
$CliStartLease = $null
$StopToHealthMs = $null
$Previous = $null
$Target = $null
$Locks = @()
$StatePath = Join-Path $HarnessHome "deploy-state-$Port.json"
$HistoryPath = Join-Path $HarnessHome 'deploy-history.jsonl'
# 未显式传参时：先用环境变量，否则沿用上次部署的地址 / Default: env var, else reuse the previously deployed addresses.
if (!$PSBoundParameters.ContainsKey('LanAddress')) {
    if ($env:HARNESS_LAN_ADDRESS) { $LanAddress = @($env:HARNESS_LAN_ADDRESS -split ',') }
    elseif (Test-Path -LiteralPath $StatePath) {
        $last = (Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json).current.arguments
        $LanAddress = @([regex]::Matches($last, '--lan-address\s+"?([0-9.]+)') | ForEach-Object { $_.Groups[1].Value })
    }
}
if (!$PSBoundParameters.ContainsKey('Keep') -and $env:HARNESS_DEPLOY_KEEP_BACKUPS) {
    $parsedKeep = 0
    if (![int]::TryParse($env:HARNESS_DEPLOY_KEEP_BACKUPS, [ref]$parsedKeep) -or $parsedKeep -lt 1 -or $parsedKeep -gt 10000) {
        throw "Invalid HARNESS_DEPLOY_KEEP_BACKUPS '$($env:HARNESS_DEPLOY_KEEP_BACKUPS)': must be an integer between 1 and 10000"
    }
    $Keep = $parsedKeep
}

function Log([string]$Message) { Write-Host "[$([DateTime]::UtcNow.ToString('o'))] $Message" }
function Native([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$Program failed (exit $LASTEXITCODE): $($Arguments -join ' ')" }
}
function GitValue([string[]]$Arguments) {
    $value = & git -C $Repo @Arguments
    if ($LASTEXITCODE -ne 0) { throw "git failed: $($Arguments -join ' ')" }
    return ($value -join "`n").Trim()
}
function JsonWrite([string]$Path, $Value) {
    $tmp = "$Path.$RunId.tmp"
    [IO.File]::WriteAllText($tmp, ($Value | ConvertTo-Json -Depth 12), $Utf8)
    # Same-volume atomic replacement; readers never see a half-written state file.
    if (Test-Path -LiteralPath $Path) { [IO.File]::Replace($tmp, $Path, "$Path.$RunId.$([Guid]::NewGuid().ToString('N')).previous") }
    else { [IO.File]::Move($tmp, $Path) }
}
function WriteHistory([string]$Result, [string]$Reason = '') {
    $row = [ordered]@{time=[DateTime]::UtcNow.ToString('o'); commit=$Commit; port=$Port;
        release=$(if ($Target) {$Target.release} else {$null}); backup=$Backup;
        result=$Result; reason=$Reason; rollback=[bool]$Rollback; run_id=$RunId; stop_to_health_ms=$StopToHealthMs}
    [IO.File]::AppendAllText($HistoryPath, (($row | ConvertTo-Json -Compress -Depth 8) + [Environment]::NewLine), $Utf8)
    Log "$Result $Reason"
}
function LockFile([string]$Path) {
    try { return [IO.File]::Open($Path, 'OpenOrCreate', 'ReadWrite', 'None') }
    catch { throw "Deployment lock is held (or inaccessible): $Path" }
}
# Same gate and lease format as CLI bootstrap. Never unlink the gate itself.
function AcquireCliStartLease([string]$Path) {
    $deadline = [DateTime]::UtcNow.AddSeconds(65)
    do {
        $gate = $null
        try { $gate = [IO.File]::Open("$Path.guard", 'OpenOrCreate', 'ReadWrite', 'None') }
        catch [IO.IOException] { if (($_.Exception.HResult -band 0xffff) -ne 32) { throw } }
        if ($gate) {
            $keep = $false
            try {
                $active = $false
                if ([IO.File]::Exists($Path)) {
                    $raw = $null
                    try { $raw = [IO.File]::ReadAllText($Path) }
                    catch [IO.FileNotFoundException] {}
                    if ($raw -match '^v1 (cli|deploy) (\d+) (\d+)$') {
                        $ownerProcess = Get-Process -Id ([int]$Matches[2]) -ErrorAction SilentlyContinue
                        $active = $ownerProcess -and ($ownerProcess.StartTime.ToFileTimeUtc().ToString() -eq $Matches[3])
                    } elseif ($raw -match '^deploy (\d+)$') {
                        $active = [bool](Get-Process -Id ([int]$Matches[1]) -ErrorAction SilentlyContinue)
                    } elseif ($null -ne $raw) {
                        $active = ([DateTime]::UtcNow - [IO.File]::GetLastWriteTimeUtc($Path)).TotalSeconds -lt 60
                    }
                    if (!$active -and $null -ne $raw) { [IO.File]::Delete($Path) }
                }
                if (!$active) {
                    $owner = "v1 deploy $PID $((Get-Process -Id $PID).StartTime.ToFileTimeUtc())"
                    $marker = $null
                    try { $marker = [IO.File]::Open($Path, 'CreateNew', 'Write', 'None') }
                    catch [IO.IOException] { if (($_.Exception.HResult -band 0xffff) -notin @(80,183)) { throw } }
                    if ($marker) {
                        try {
                            $bytes = $Utf8.GetBytes($owner)
                            $marker.Write($bytes, 0, $bytes.Length)
                        } finally { $marker.Dispose() }
                        $keep = $true
                        return @{gate=$gate; path=$Path; owner=$owner}
                    }
                }
            } finally { if (!$keep) { $gate.Dispose() } }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "CLI startup lease is still held: $Path"
}
function ReleaseCliStartLease($Lease) {
    if (!$Lease) { return }
    try {
        if ([IO.File]::Exists($Lease.path) -and [IO.File]::ReadAllText($Lease.path) -ceq $Lease.owner) {
            [IO.File]::Delete($Lease.path)
        }
    } catch { Log "Could not release CLI startup lease: $_" }
    finally { $Lease.gate.Dispose() }
}
function CheckBridge([string]$Directory) {
    foreach ($f in @('bridge/claude/main.mjs','bridge/claude/models.mjs','bridge/mcp/harness-tools.mjs','runners/run-code/runner.mjs','bridge/claude/node_modules')) {
        if (!(Test-Path -LiteralPath (Join-Path $Directory $f))) { throw "Bridge/runtime file missing: $Directory/$f" }
    }
    Push-Location (Join-Path $Directory 'bridge/claude')
    try {
        Native 'node' @('-e', "const s=require('@anthropic-ai/claude-agent-sdk'); if(typeof s.query!=='function')throw Error('SDK query missing'); console.log('bridge SDK require OK')")
    } finally { Pop-Location }
}
function BuildRelease([string]$Hash) {
    $dir = Join-Path $ReleaseRoot $Hash.Substring(0,12)
    $manifest = Join-Path $dir 'deploy-release.json'
    if (Test-Path -LiteralPath $dir) {
        if (!(Test-Path -LiteralPath $manifest)) { throw "Incomplete release retained at $dir; inspect it and use a different ReleaseRoot (nothing is deleted automatically)" }
        $meta = Get-Content -Raw -LiteralPath $manifest | ConvertFrom-Json
        if ($meta.commit -ne $Hash) { throw "Release hash collision: $dir" }
        Log "Reuse immutable release $dir"
    } else {
        Log "Build $Hash while old service stays up"
        Native 'git' @('-C',$Repo,'worktree','add','--detach',$dir,$Hash)
        Push-Location $dir
        try {
            Native 'npm.cmd' @('--prefix','web','ci','--no-audit','--no-fund')
            Native 'npm.cmd' @('--prefix','bridge/claude','ci','--no-audit','--no-fund')
            Native 'npm.cmd' @('--prefix','web','run','build')
            # One serialized build cache; never launch its executable (Windows locks running EXEs).
            Native 'cargo' @('build','--locked','--release','-p','harness-cli','--target-dir',$TargetDir)
            Copy-Item -LiteralPath (Join-Path $TargetDir 'release/harness.exe') -Destination (Join-Path $dir 'harness.exe')
            CheckBridge $dir
            if (!(Test-Path -LiteralPath (Join-Path $dir 'web/dist/index.html'))) { throw 'Missing built web UI' }
            $releaseMeta = [ordered]@{commit=$Hash; built_at=[DateTime]::UtcNow.ToString('o'); release=$dir}
            # Stage older cold-only commits without falsely advertising the invoking script's protocol.
            if (Test-Path -LiteralPath (Join-Path $dir 'crates/cli/src/hot_managed.rs')) {
                $reported = @(& (Join-Path $dir 'harness.exe') keeper protocol)
                [uint32]$protocol = 0
                if ($LASTEXITCODE -ne 0 -or $reported.Count -ne 1 -or
                    ![uint32]::TryParse(([string]$reported[0]).Trim(), [Globalization.NumberStyles]::None,
                        [Globalization.CultureInfo]::InvariantCulture, [ref]$protocol) -or $protocol -eq 0) {
                    throw 'Staged executable did not report a positive hot protocol'
                }
                $releaseMeta['hot_protocol'] = $protocol
            }
            JsonWrite $manifest $releaseMeta
        } finally { Pop-Location }
    }
    foreach ($required in @('harness.exe','web/dist/index.html')) {
        if (!(Test-Path -LiteralPath (Join-Path $dir $required))) { throw "Release artifact missing: $dir/$required" }
    }
    CheckBridge $dir
    $args = @('serve','--port',"$Port",'--data-dir',(QuoteArg (Join-Path $HarnessHome 'data')),
        # CLI loads/creates config.json under --auth-dir; explicit --config requires an existing file.
        '--auth-dir',(QuoteArg $HarnessHome),
        '--web-dist',(QuoteArg (Join-Path $dir 'web/dist')),'--no-open')
    foreach ($ip in $LanAddress) { if ($ip -ne 'none') { $args += @('--lan-address',(QuoteArg $ip)) } }
    return [pscustomobject]@{commit=$Hash; release=$dir; exe=(Join-Path $dir 'harness.exe'); arguments=($args -join ' '); working_dir=$dir}
}
function OptionValue([string]$Command, [string]$Name) {
    $m = [regex]::Match($Command, '(?:^|\s)' + [regex]::Escape($Name) + '\s+(?:"([^"]*)"|(\S+))')
    if (!$m.Success) { return $null }
    if ($m.Groups[1].Success) { return $m.Groups[1].Value }; return $m.Groups[2].Value
}
function InspectCurrent($State) {
    $ids = @(Get-HarnessListenerIds $Port)
    if ($ids.Count -eq 0) { return $null }
    if ($ids.Count -ne 1) { throw "Port $Port has multiple owners; refusing to stop anything" }
    $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$($ids[0])"
    if (!$proc -or $proc.Name -ne 'harness.exe' -or !$proc.ExecutablePath -or !$proc.CommandLine) { throw "Port $Port is not an inspectable harness.exe" }
    $start = (Get-Process -Id $proc.ProcessId).StartTime.ToUniversalTime().Ticks
    if ($State) {
        if ($proc.ExecutablePath -ine $State.current.exe) { throw 'Listener does not match deploy state; refusing to stop it' }
        $dataDir = OptionValue $proc.CommandLine '--data-dir'
        if (!$dataDir) { $dataDir = Join-Path $env:USERPROFILE '.harness/data' }
        if (![IO.Path]::IsPathRooted($dataDir) -or
            [IO.Path]::GetFullPath($dataDir) -ine (Join-Path $HarnessHome 'data')) {
            throw 'Listener data directory does not match this deployment; refusing to stop it'
        }
        return [pscustomobject]@{id=$proc.ProcessId; ticks=$start; descriptor=$State.current}
    }
    # Bootstrap the manual deployment only if its explicit/default data paths match this home.
    $cmd = $proc.CommandLine
    $m = [regex]::Match($cmd, '^\s*(?:"[^"]+"|\S+)\s+(serve(?:\s.*)?)$')
    if (!$m.Success) { throw 'Cannot safely adopt existing harness command line' }
    $raw = $m.Groups[1].Value
    $effectivePort = OptionValue $raw '--port'
    if (!$effectivePort) { $effectivePort = '8787' }
    if ([int]$effectivePort -ne $Port) { throw 'Existing process port does not match' }
    $defaultHome = Join-Path $env:USERPROFILE '.harness'
    foreach ($pair in @(@('--auth-dir',$HarnessHome,$defaultHome), @('--data-dir',(Join-Path $HarnessHome 'data'),(Join-Path $defaultHome 'data')), @('--config',(Join-Path $HarnessHome 'config.json'),(Join-Path $defaultHome 'config.json')))) {
        $value = OptionValue $raw $pair[0]
        if (!$value) { $value = $pair[2] }
        if ([IO.Path]::GetFullPath($value) -ine [IO.Path]::GetFullPath($pair[1])) { throw "Unmanaged process uses another $($pair[0]); refusing adoption" }
    }
    $web = OptionValue $raw '--web-dist'
    if (!$web -or ![IO.Path]::IsPathRooted($web)) { throw 'Adopting manual deployment requires absolute --web-dist' }
    $dir = Split-Path (Split-Path $web -Parent) -Parent
    CheckBridge $dir
    $legacyCommit = & git -C $dir rev-parse HEAD
    if ($LASTEXITCODE -ne 0) { throw 'Cannot identify previous manual deployment commit' }
    if ($raw -notmatch '(?:^|\s)--no-open(?:\s|$)') { $raw += ' --no-open' }
    $desc = [pscustomobject]@{commit="$legacyCommit"; release=$dir; exe=$proc.ExecutablePath; arguments=$raw; working_dir=$dir}
    Log "Adopt existing PID $($proc.ProcessId) at $dir as rollback target"
    return [pscustomobject]@{id=$proc.ProcessId; ticks=$start; descriptor=$desc}
}
function FormatByteSize([long]$Bytes) {
    if ($Bytes -ge 1GB) { return ('{0:N2} GB' -f ($Bytes / 1GB)) }
    if ($Bytes -ge 1MB) { return ('{0:N2} MB' -f ($Bytes / 1MB)) }
    if ($Bytes -ge 1KB) { return ('{0:N2} KB' -f ($Bytes / 1KB)) }
    return "$Bytes B"
}
function GetDirectorySizeBytes([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { return [long]0 }
    [long]$total = 0
    $stack = New-Object 'System.Collections.Generic.Stack[IO.DirectoryInfo]'
    $stack.Push((New-Object IO.DirectoryInfo($Path)))
    while ($stack.Count -gt 0) {
        $dir = $stack.Pop()
        foreach ($file in $dir.EnumerateFiles()) {
            if (($file.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0) {
                $total += $file.Length
            }
        }
        foreach ($sub in $dir.EnumerateDirectories()) {
            if (($sub.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0) {
                $stack.Push($sub)
            }
        }
    }
    return $total
}
function ResolveBackupRoot([string]$HomePath, [string]$ConfiguredRoot = $env:HARNESS_DEPLOY_BACKUP_ROOT, [switch]$CreateIfMissing) {
    $candidate = if ($ConfiguredRoot -and $ConfiguredRoot.Trim()) { $ConfiguredRoot.Trim() } else { 'D:\harness-backups' }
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
    [long]$sourceBytes = GetDirectorySizeBytes (Join-Path $HomePath 'data')
    foreach ($name in @('config.json', 'auth.key')) {
        $f = Join-Path $HomePath $name
        if (Test-Path -LiteralPath $f) {
            $sourceBytes += (Get-Item -LiteralPath $f).Length
        }
    }
    [long]$requiredBytes = [long][Math]::Ceiling($sourceBytes * 1.2)
    $rootPath = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($TargetBackupRoot))
    [long]$freeBytes = if ($null -ne $AvailableBytesOverride) {
        [long]$AvailableBytesOverride
    } else {
        ([IO.DriveInfo]::new($rootPath)).AvailableFreeSpace
    }
    Log ("Pre-stop backup space check on {0} (backup root {1}): source={2}, required(1.2x)={3}, available={4}" -f $rootPath, $TargetBackupRoot, (FormatByteSize $sourceBytes), (FormatByteSize $requiredBytes), (FormatByteSize $freeBytes))
    if ($freeBytes -lt $requiredBytes) {
        $enMsg = "Insufficient disk space on {0} for pre-stop backup: required {1} (source {2} * 1.2), available {3}. Clean up old backups under {4} or free disk space before deploying."
        # UTF-8 encoded Chinese message for PowerShell 5.1 compatibility without file BOM:
        $cnMsg = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('5aSH5Lu95omA5Zyo55uYIHswfSDlj6/nlKjnqbrpl7TkuI3otrPvvJrpooTorqHpnIDopoEgezF977yI5rqQ5pWw5o2uIHsyfSDnmoQgMS4yIOWAje+8ie+8jOW9k+WJjeWPr+eUqCB7M33jgILor7flhYjmuIXnkIYgezR9IOS4i+eahOaXp+Wkh+S7veaIlumHiuaUvuejgeebmOepuumXtOWQjuWGjemDqOe9suOAgg=='))
        throw (("$enMsg / $cnMsg") -f $rootPath, (FormatByteSize $requiredBytes), (FormatByteSize $sourceBytes), (FormatByteSize $freeBytes), $TargetBackupRoot)
    }
}
function CopySnapshot([string]$Destination) {
    Native 'node' @((Join-Path $PSScriptRoot 'deploy-snapshot.mjs'),$HarnessHome,$Destination)
}
function Read-DeployBusy([int]$TimeoutMs) {
    $program = (Get-Command node -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $program
    $info.Arguments = "$(QuoteArg (Join-Path $PSScriptRoot 'deploy-busy.mjs')) $(QuoteArg $HarnessHome)"
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $p.StandardOutput.ReadToEndAsync()
        $stderr = $p.StandardError.ReadToEndAsync()
        if (!$p.WaitForExit($TimeoutMs)) {
            $p.Kill()
            throw 'Busy probe timed out; deployment postponed'
        }
        if ($p.ExitCode -ne 0) { throw 'Cannot read live activity from the instance database; deployment postponed' }
        $counts = $stdout.GetAwaiter().GetResult() | ConvertFrom-Json
        foreach ($key in @('parent_runs','child_runs','background_jobs','pending_inputs')) {
            $field = $counts.PSObject.Properties[$key]
            if (!$field -or (($field.Value -isnot [int]) -and ($field.Value -isnot [long])) -or $field.Value -lt 0) {
                throw 'Invalid busy probe result; deployment postponed'
            }
        }
        return $counts
    } finally { $p.Dispose() }
}
function Wait-DeployIdle($Owner, [int]$Seconds) {
    if (!$Owner -or $Force) { return }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $budget = [long]$Seconds * 1000
    do {
        $probeMs = if ($Seconds -eq 0) { 3000 } else { [int][Math]::Min(3000, [Math]::Max(1, $budget - $clock.ElapsedMilliseconds)) }
        $counts = Read-DeployBusy $probeMs
        if ($counts.parent_runs -eq 0 -and $counts.child_runs -eq 0 -and
            $counts.background_jobs -eq 0 -and $counts.pending_inputs -eq 0) { return }
        $reason = "parent runs=$($counts.parent_runs), child runs=$($counts.child_runs), background jobs=$($counts.background_jobs), accepted inputs=$($counts.pending_inputs)"
        $remaining = $budget - $clock.ElapsedMilliseconds
        if ($remaining -le 0) { throw "Active work ($reason); deployment postponed" }
        Log "Waiting for idle ($reason)"
        Start-Sleep -Milliseconds ([int][Math]::Min(1000, $remaining))
        if ($clock.ElapsedMilliseconds -ge $budget) { throw "Active work ($reason); deployment postponed" }
    } while ($true)
}
function StopOwned($Owner) {
    if (!$Owner) { return }
    $p = Get-Process -Id $Owner.id -ErrorAction SilentlyContinue
    if (!$p) { return }
    if ($p.StartTime.ToUniversalTime().Ticks -ne $Owner.ticks) { throw 'PID reused; refusing to terminate it' }
    Log "Stop verified harness PID $($Owner.id), port $Port (including its child processes)"
    & taskkill.exe /PID "$($Owner.id)" /T /F | Out-Host
    $killExit = $LASTEXITCODE
    $until = [DateTime]::UtcNow.AddSeconds(15)
    # 进程树里个别子进程可能报 "operation not supported"（正在退出的进程等），taskkill 返回 255；
    # 只要主进程已退出、端口已释放就算停止成功，否则才判失败。
    # A child that cannot be terminated makes taskkill exit 255; succeed if the owner is gone and the port frees.
    if ($killExit -ne 0) {
        while (Get-Process -Id $Owner.id -ErrorAction SilentlyContinue) {
            if ([DateTime]::UtcNow -gt $until) { throw "taskkill.exe failed (exit $killExit) and PID $($Owner.id) is still running" }
            Start-Sleep -Milliseconds 100
        }
        Log "taskkill exit $killExit, but PID $($Owner.id) has exited; continuing"
    }
    while (Test-HarnessPortInUse $Port) {
        if ([DateTime]::UtcNow -gt $until) { throw "Port $Port did not become free" }
        Start-Sleep -Milliseconds 100
    }
}
function GetUserPath() { return [Environment]::GetEnvironmentVariable('Path','User') }
function SetUserPath([string]$Value) {
    [Environment]::SetEnvironmentVariable('Path',$Value,'User')
    # Notify Explorer/new terminals without touching the machine PATH.
    if (-not ('HarnessEnvironmentBroadcast' -as [type])) {
        Add-Type -TypeDefinition 'using System;using System.Runtime.InteropServices;public static class HarnessEnvironmentBroadcast{[DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)]public static extern IntPtr SendMessageTimeout(IntPtr h,uint m,UIntPtr w,string l,uint f,uint t,out UIntPtr r);}'
    }
    $result=[UIntPtr]::Zero
    [void][HarnessEnvironmentBroadcast]::SendMessageTimeout([IntPtr]0xffff,0x1a,[UIntPtr]::Zero,'Environment',2,1000,[ref]$result)
}
function InstallCli($Desc, [string]$Bin = (Join-Path $env:USERPROFILE '.harness/bin')) {
    $destination=Join-Path $Bin 'harness.exe'
    if ($DryRun) { Log "DRY RUN CLI: copy $($Desc.exe) -> $destination; rename occupied executable first; append bin to USER Path only if absent (deploy and rollback)"; return }
    New-Item -ItemType Directory -Path $Bin -Force | Out-Null
    $staged=Join-Path $Bin ("harness.$RunId.$([Guid]::NewGuid().ToString('N')).tmp")
    Copy-Item -LiteralPath $Desc.exe -Destination $staged
    $old=$null
    try {
        if (Test-Path -LiteralPath $destination) {
            # Windows permits renaming an in-use executable while refusing to overwrite it.
            $old="$destination.$RunId.$([Guid]::NewGuid().ToString('N')).previous"
            Move-Item -LiteralPath $destination -Destination $old
        }
        Move-Item -LiteralPath $staged -Destination $destination
    } catch {
        if ($old -and !(Test-Path -LiteralPath $destination)) { Move-Item -LiteralPath $old -Destination $destination }
        throw
    }
    $userPath=GetUserPath
    $normalized=[IO.Path]::GetFullPath($Bin).TrimEnd('\','/')
    $present=$false
    foreach ($part in ($userPath -split ';')) {
        $part=$part.Trim().Trim('"')
        if ($part) { try { if ([IO.Path]::GetFullPath([Environment]::ExpandEnvironmentVariables($part)).TrimEnd('\','/') -ieq $normalized) { $present=$true } } catch {} }
    }
    if (!$present) {
        $updated=if ([string]::IsNullOrEmpty($userPath)) {$Bin} else {$userPath.TrimEnd(';')+';'+$Bin}
        SetUserPath $updated
    }
    Log "CLI installed: $destination (User PATH; open a new terminal to use harness)"
}
function StartRelease($Desc) {
    if (Test-HarnessPortInUse $Port) { throw "Port $Port became occupied; refusing to start" }
    if (!$DryRun) { Wait-HarnessPortBindable $Port }
    $logBase = Join-Path $HarnessHome "logs/$Port-$($Desc.commit.Substring(0,[Math]::Min(12,$Desc.commit.Length)))-$RunId-$([Guid]::NewGuid().ToString('N').Substring(0,6))"
    $running = Start-HarnessInstance $Desc $logBase
    Log "Started PID $($running.id); logs: $logBase.out / .err"
    return $running
}
function Smoke($Running) {
    Assert-HarnessListener $Running $Port
    foreach ($file in @($Running.stdout,$Running.stderr)) {
        if (Test-Path -LiteralPath $file) {
            $bad = Select-String -LiteralPath $file -Pattern '(?i)\bpanic(?:ked)?\b|\bERROR\b|SDK_UNAVAILABLE_OR_NO_REWIND|claude-bridge unavailable/degraded' | Select-Object -First 1
            if ($bad) { throw "Smoke log failure: $($bad.Line) [$file]" }
        }
    }
    Invoke-HarnessSmoke $Port $HarnessHome
    Assert-HarnessListener $Running $Port
    Log "Smoke passed: correct PID and clean startup logs"
}
# The release and state.previous are the real rollback target. Keep only one
# extra predecessor per file; retry any occupied Windows binaries next time.
function PrunePreviousCopies([string]$Path) {
    $leaf = [IO.Path]::GetFileName($Path)
    $pattern = '^' + [regex]::Escape($leaf) + '\.\d{8}T\d{9}-\d+-[0-9a-f]{8}\.[0-9a-f]{32}\.previous$'
    $copies = @(Get-ChildItem -LiteralPath (Split-Path -Parent $Path) -File -Filter "$leaf.*.previous" |
        Where-Object Name -match $pattern | Sort-Object Name -Descending)
    foreach ($old in @($copies | Select-Object -Skip 1)) {
        try { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop }
        catch { Log "  could not delete $($old.FullName); will retry after next deployment: $_" }
    }
}
function PruneDeploymentCopies {
    PrunePreviousCopies $StatePath
    PrunePreviousCopies (Join-Path $env:USERPROFILE '.harness/bin/harness.exe')
}
function Retention {
    # Only this port's script-generated backups are pruned; other names (manual, other ports) stay.
    $pattern = "^backup-pre-\d{8}T\d{9}-[0-9a-f]{12}-\d{8}T\d{9}-$Port-[0-9a-f]{8}$"
    $effectiveBackupRoot = if (Get-Variable -Name BackupRoot -ErrorAction SilentlyContinue) { $BackupRoot } else { $HarnessHome }
    $dirsToPrune = New-Object 'System.Collections.Generic.List[string]'
    $dirsToPrune.Add([IO.Path]::GetFullPath($effectiveBackupRoot).TrimEnd('\','/'))
    $normalizedHome = [IO.Path]::GetFullPath($HarnessHome).TrimEnd('\','/')
    if ($dirsToPrune -notcontains $normalizedHome) { $dirsToPrune.Add($normalizedHome) }
    Log "Retention: keep newest $Keep backups for port $Port; delete older ones"
    foreach ($dirPath in $dirsToPrune) {
        if (!(Test-Path -LiteralPath $dirPath)) { continue }
        $backups = @(Get-ChildItem -LiteralPath $dirPath -Directory -Filter 'backup-pre-*' | Where-Object Name -match $pattern | Sort-Object Name -Descending)
        foreach ($old in @($backups | Select-Object -Skip $Keep)) {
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

try {
    if ($StageOnly -and ($Force -or $Rollback)) { throw '-StageOnly cannot be combined with -Force or -Rollback' }
    $Hash = GitValue @('rev-parse','--verify',"$Commit^{commit}")
    $Commit = $Hash
    $state = $null
    if (Test-Path -LiteralPath $StatePath) { $state = Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json }
    if ($Rollback) {
        if (!$state -or !$state.previous) { throw "No previous release recorded for $HarnessHome port $Port" }
        # Mandatory commit is a safety guard: rollback must name the expected previous commit.
        if ($state.previous.commit -ne $Hash) { throw "Rollback target mismatch: previous commit is $($state.previous.commit)" }
        $Target = $state.previous
    }
    if ($DryRun) {
        if ($StageOnly) {
            Log "DRY RUN STAGE: build/reuse ${Hash} in $ReleaseRoot only; no deploy or process action"
            exit 0
        }
        $plannedBackupRoot = ResolveBackupRoot $HarnessHome
        Log "DRY RUN: no directories, locks, builds, backups, history writes, process starts or stops"
        Log "Commit=$Hash; port=$Port; home=$HarnessHome; backup root=$plannedBackupRoot; release root=$ReleaseRoot"
        Log "Plan: build/reuse (target dir $TargetDir) -> bridge check -> wait for idle -> online SQLite and file backup -> recheck idle -> verify/stop owner -> start hidden (--no-open) -> measure stop-to-health -> healthz/session.list/decision.get/cache.keepalive.get smoke -> commit state"
        Log "Failure after stop: restart recorded previous executable (no automatic data downgrade). Keep=$Keep; after success older deploy backups of this port are deleted, releases are kept."
        if ($Rollback) { Log "Rollback target=$($Target.release)" }
        $plannedExe=if ($Rollback) {$Target.exe} else {Join-Path (Join-Path $ReleaseRoot $Hash.Substring(0,12)) "harness.exe"}
        InstallCli ([pscustomobject]@{exe=$plannedExe})
        exit 0
    }
    New-Item -ItemType Directory -Path $HarnessHome,$ReleaseRoot,(Join-Path $HarnessHome 'logs') -Force | Out-Null
    if (!$StageOnly) { $BackupRoot = ResolveBackupRoot $HarnessHome -CreateIfMissing }
    # Serialize across ports in the same home and across homes sharing build/release storage.
    $Locks += LockFile (Join-Path $HarnessHome 'deploy.lock')
    $Locks += LockFile (Join-Path $ReleaseRoot '.deploy.lock')
    # Re-read state only after locking (the pre-lock value is for dry-run planning only).
    $state = $null
    if (Test-Path -LiteralPath $StatePath) { $state = Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json }
    if ($Rollback) {
        if (!$state -or !$state.previous -or $state.previous.commit -ne $Hash) { throw 'Rollback state changed while waiting for lock' }
        $Target = $state.previous
        CheckBridge $Target.working_dir
    } else {
        $Target = [pscustomobject]@{release=(Join-Path $ReleaseRoot $Hash.Substring(0,12))}
        $Target = BuildRelease $Hash
    }
    if ($StageOnly) { Log "Staged $($Target.commit) at $($Target.release); listener unchanged"; exit 0 }
    $CliStartLease = AcquireCliStartLease (Join-Path $HarnessHome "cli-start-$Port.lock")
    $owner = InspectCurrent $state
    if ($owner) { $Previous = $owner.descriptor }
    elseif ($state) {
        $Previous = $state.current
        # Restarting a stopped current release must preserve the real previous slot.
        if ($state.current.commit -eq $Target.commit -and $state.current.exe -ieq $Target.exe) { $Previous = $state.previous }
    }
    if ($Previous -and $Previous.commit -eq $Target.commit -and $Previous.exe -ieq $Target.exe) { throw 'Already current; refusing a redundant restart' }
    if ($Previous) {
        if (!(Test-Path -LiteralPath $Previous.exe)) { throw 'Previous executable missing: cannot guarantee rollback' }
        CheckBridge $Previous.working_dir
    }
    if ($owner -and $Force) { Log "WARNING: -Force skips busy checks; active work may be interrupted" }
    Wait-DeployIdle $owner $IdleWaitSeconds
    AssertBackupDiskSpace $HarnessHome $BackupRoot
    $Backup = Join-Path $BackupRoot "backup-pre-$Stamp-$($Hash.Substring(0,12))-$RunId"
    Log "Pre-stop backup: $Backup/pre-stop (online SQLite snapshot plus live file copy)"
    try {
        CopySnapshot (Join-Path $Backup 'pre-stop')
        JsonWrite (Join-Path $Backup 'deployment.json') ([ordered]@{time=[DateTime]::UtcNow.ToString('o'); target=$Target; previous=$Previous; port=$Port})
    } catch {
        if ($Backup -and (Test-Path -LiteralPath $Backup)) {
            try {
                [IO.Directory]::Delete($Backup, $true)
                Log "Cleaned up incomplete backup directory: $Backup"
            } catch {
                Log "WARNING: Failed to clean up incomplete backup directory ${Backup}: $_"
            }
        }
        $Backup = $null
        throw
    }
    # A new run may have started during the backup; do not enter rollback on refusal.
    Wait-DeployIdle $owner 0
    # Set before stopping: even a stop timeout/failure attempts recovery, but never kills an unknown owner.
    $Stopped = $true
    $switchTimer = [Diagnostics.Stopwatch]::StartNew()
    StopOwned $owner
    $NewProcess = StartRelease $Target
    $null = Wait-HarnessHealth $NewProcess $Port $SmokeTimeoutSeconds $Target.commit
    $switchTimer.Stop()
    if ($owner) {
        $StopToHealthMs = $switchTimer.ElapsedMilliseconds
        Log "Stop-to-health: ${StopToHealthMs} ms (smoke follows)"
    } else { Log "Start-to-health (no previous listener): $($switchTimer.ElapsedMilliseconds) ms" }
    Smoke $NewProcess
    InstallCli $Target
    JsonWrite $StatePath ([ordered]@{current=$Target; previous=$Previous; process_id=$NewProcess.id; changed_at=[DateTime]::UtcNow.ToString('o')})
    WriteHistory $(if ($Rollback) {'rollback-ok'} else {'deploy-ok'})
    try { PruneDeploymentCopies; Retention } catch { Log "Retention failed (service is healthy): $_" }
} catch {
    $reason = $_.Exception.Message
    Log "FAILED: $reason"
    if (!$DryRun -and (Test-Path -LiteralPath $HarnessHome)) {
        try { WriteHistory 'failed' $reason } catch { Log "WriteHistory write failed: $_" }
    }
    if ($Stopped) {
        try {
            if ($NewProcess) { StopOwned $NewProcess }
            if ($Previous) {
                Log "Automatic rollback: $($Previous.release); reason: $reason"
                $restored = StartRelease $Previous
                $null = Wait-HarnessHealth $restored $Port $SmokeTimeoutSeconds
                Smoke $restored
                InstallCli $Previous
                # Preserve the old previous slot; failed target never becomes a valid rollback target.
                $oldPrevious = $null
                if ($state) { $oldPrevious = $state.previous }
                JsonWrite $StatePath ([ordered]@{current=$Previous; previous=$oldPrevious; process_id=$restored.id; changed_at=[DateTime]::UtcNow.ToString('o')})
                WriteHistory 'auto-rollback-ok' $reason
                try { PruneDeploymentCopies } catch { Log "Retention failed (rollback is healthy): $_" }
            } else { WriteHistory 'no-previous-release' 'First deployment failed; no prior executable to restart' }
        } catch {
            Log "AUTOMATIC ROLLBACK FAILED: $_"
            try { WriteHistory 'auto-rollback-failed' "$reason; recovery: $_" } catch { Log "WriteHistory write failed: $_" }
        }
    }
    exit 1
} finally {
    ReleaseCliStartLease $CliStartLease
    foreach ($handle in $Locks) { $handle.Dispose() }
}
