#requires -Version 5.1
<#
.SYNOPSIS
Start, smoke-test, or stop a local-only Harness acceptance instance.
.EXAMPLE
.\scripts\acceptance.ps1 Start -TargetDir .\target\acceptance
.EXAMPLE
.\scripts\acceptance.ps1 Start -Commit 4336dc5 -TargetDir .\target\acceptance -Reset
.EXAMPLE
.\scripts\acceptance.ps1 Smoke
.EXAMPLE
.\scripts\acceptance.ps1 Stop
#>
[CmdletBinding()]
param(
    [Parameter(Position=0)][ValidateSet('Start','Smoke','Stop')][string]$Action = 'Start',
    [ValidateRange(1,65535)][int]$Port = 18900,
    [ValidatePattern('^[a-fA-F0-9]{7,40}$')][string]$Commit,
    [ValidateSet('debug','release')][string]$Profile = 'debug',
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [ValidateRange(5,600)][int]$StartupTimeoutSeconds = 90,
    [switch]$Reset
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'deploy/lib/instance.ps1')
$Repo = Split-Path $PSScriptRoot -Parent
if (!$TargetDir) { $TargetDir = Join-Path $Repo 'target' }
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
$Root = [IO.Path]::GetFullPath((Join-Path $env:USERPROFILE '.harness-accept'))
$InstanceHome = Join-Path $Root 'instance'
$Runs = Join-Path $Root 'runs'
$Sources = Join-Path $Root 'sources'
$StateFile = Join-Path $Root 'instance.json'
$Marker = Join-Path $Root 'acceptance-layout-v1'
$LockPath = Join-Path $Root 'acceptance.lock'
$lock = $null
$running = $null
$state = $null

function CheckPort([int]$SelectedPort) {
    if ($SelectedPort -lt 1 -or $SelectedPort -gt 65535 -or $SelectedPort -eq 8787) { throw "Port $SelectedPort is invalid or reserved for the installed service" }
}
function RejectLink([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Refusing reparse point: $Path" }
}
function Native([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$Program failed (exit $LASTEXITCODE)" }
}
function GitValue([string[]]$Arguments) {
    $value = & git @Arguments
    if ($LASTEXITCODE -ne 0) { throw "git failed: $($Arguments -join ' ')" }
    return ($value -join "`n").Trim()
}
function SaveState($State) {
    $temp = "$StateFile.$([Guid]::NewGuid().ToString('N')).tmp"
    [IO.File]::WriteAllText($temp, ($State | ConvertTo-Json), (New-Object Text.UTF8Encoding($false)))
    if ([IO.File]::Exists($StateFile)) { [IO.File]::Replace($temp, $StateFile, "$temp.previous") }
    else { [IO.File]::Move($temp, $StateFile) }
}
function FindOwned($State) {
    CheckPort $State.port
    if ($State.run -cnotmatch '^[0-9a-f]{32}$') { throw 'Invalid acceptance run ID' }
    $expected = Join-Path (Join-Path $Runs $State.run) 'harness.exe'
    if (!$State.pid) {
        # Recover an interrupted launch using its unique staged executable path, never the port alone.
        $matchesOnDisk = @(Get-CimInstance Win32_Process -Filter "Name='harness.exe'" | Where-Object ExecutablePath -ieq $expected)
        if ($matchesOnDisk.Count -eq 0) { return $null }
        if ($matchesOnDisk.Count -ne 1) { throw 'Multiple processes match the pending acceptance run' }
        $proc = $matchesOnDisk[0]
    } else {
        $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$($State.pid)"
        if (!$proc) { return $null }
    }
    $p = Get-Process -Id $proc.ProcessId -ErrorAction SilentlyContinue
    if (!$p) { return $null }
    $ticks = $p.StartTime.ToUniversalTime().Ticks
    if ($State.ticks -and $State.ticks -ne $ticks) { return $null } # Stale state, PID reused.
    if ($proc.ExecutablePath -ine $expected) { throw 'Stored PID does not match the staged acceptance executable' }
    return [pscustomobject]@{id=$p.Id; ticks=$ticks; process=$p}
}
function StopOwned($State) {
    $proc = FindOwned $State
    if (!$proc) { return }
    Native 'taskkill.exe' @('/PID',"$($proc.id)",'/T','/F')
    if (!$proc.process.WaitForExit(5000)) { throw 'Acceptance process did not exit' }
    Write-Host "Stopped acceptance PID $($proc.id) on port $($State.port)"
}
# Every run has its own copy of the program and of the web UI. Call this while no run is active.
function RemoveOldRuns {
    foreach ($old in @(Get-ChildItem -LiteralPath $Runs -Directory -ErrorAction SilentlyContinue | Where-Object Name -cmatch '^[0-9a-f]{32}$')) {
        try { [IO.Directory]::Delete($old.FullName, $true) }
        catch { Write-Host "Could not delete the old run $($old.FullName): $($_.Exception.Message)" }
    }
}
# A checkout with its dependencies takes hundreds of megabytes. Git keeps one that contains changes.
function RemoveOldSources([string]$Current) {
    foreach ($old in @(Get-ChildItem -LiteralPath $Sources -Directory | Where-Object { $_.Name -cmatch '^[0-9a-f]{40}$' -and $_.Name -ne $Current })) {
        & git -C $Repo worktree remove $old.FullName | Out-Host
        if ($LASTEXITCODE -ne 0) { Write-Host "Kept the checkout $($old.FullName)" }
    }
}
function PrepareSource([string]$Hash) {
    if (!$Hash) { return $Repo }
    New-Item -ItemType Directory -Path $Sources -Force | Out-Null
    RemoveOldSources $Hash
    $dir = Join-Path $Sources $Hash
    RejectLink $dir
    if (!(Test-Path -LiteralPath $dir)) { Native 'git' @('-C',$Repo,'worktree','add','--detach',$dir,$Hash) }
    if ((GitValue @('-C',$dir,'rev-parse','HEAD')) -ne $Hash -or (GitValue @('-C',$dir,'status','--porcelain','--untracked-files=no'))) { throw 'Acceptance source worktree is not clean at the requested commit' }
    Push-Location $dir
    try {
        Native 'npm.cmd' @('--prefix','web','ci','--no-audit','--no-fund')
        Native 'npm.cmd' @('--prefix','bridge/claude','ci','--no-audit','--no-fund')
        Native 'npm.cmd' @('--prefix','web','run','build')
        $cargoArgs = @('build','--locked','-p','harness-cli','--target-dir',$TargetDir)
        if ($Profile -eq 'release') { $cargoArgs += '--release' }
        Native 'cargo' $cargoArgs
    } finally { Pop-Location }
    return $dir
}

try {
    CheckPort $Port
    if ($Action -ne 'Start' -and ($Reset -or $Commit)) { throw '-Commit and -Reset apply only to Start' }
    if ($Action -ne 'Start' -and !(Test-Path -LiteralPath $Root)) {
        if ($Action -eq 'Stop') { Write-Host 'No acceptance instance'; exit 0 }
        throw 'No acceptance instance'
    }
    foreach ($path in @($Root,$InstanceHome,$Runs,$Sources,$StateFile,$Marker,$LockPath)) { RejectLink $path }
    New-Item -ItemType Directory -Path $Root -Force | Out-Null
    $lock = [IO.File]::Open($LockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    if (!(Test-Path -LiteralPath $Marker -PathType Leaf)) {
        if ($Action -ne 'Start' -or @(Get-ChildItem -LiteralPath $Root -Force | Where-Object Name -ne 'acceptance.lock').Count -gt 0) {
            throw "Refusing to use unmarked directory: $Root"
        }
        [IO.File]::WriteAllText($Marker, 'Harness acceptance layout v1')
    }
    if (Test-Path -LiteralPath $StateFile) { $state = Get-Content -LiteralPath $StateFile -Raw | ConvertFrom-Json }
    if ($Action -ne 'Start') {
        if (!$state) {
            if ($Action -eq 'Stop') { Write-Host 'No acceptance instance'; exit 0 }
            throw 'No acceptance instance'
        }
        if ($PSBoundParameters.ContainsKey('Port') -and $Port -ne $state.port) { throw 'Requested port does not match the tracked acceptance instance' }
        if ($Action -eq 'Stop') { StopOwned $state; exit 0 }
        $owned = FindOwned $state
        if (!$owned) { throw 'Acceptance instance is not running' }
        Assert-HarnessListener $owned $state.port
        Invoke-HarnessSmoke $state.port $InstanceHome
        exit 0
    }
    if ($state -and (FindOwned $state)) { throw 'An acceptance instance is already running; use Stop first' }
    if (Test-HarnessPortInUse $Port) { throw "Port $Port is occupied; nothing was stopped" }
    $hash = if ($Commit) { GitValue @('-C',$Repo,'rev-parse','--verify',"$Commit^{commit}") } else { '' }
    $source = PrepareSource $hash
    $exe = Join-Path $TargetDir "$Profile/harness.exe"
    $dist = Join-Path $source 'web/dist'
    if (!(Test-Path -LiteralPath $exe -PathType Leaf) -or !(Test-Path -LiteralPath (Join-Path $dist 'index.html') -PathType Leaf)) {
        throw 'Missing current build: build harness-cli and web first, or supply -Commit'
    }
    if (!(Test-Path -LiteralPath (Join-Path $source 'bridge/claude/node_modules') -PathType Container)) { throw 'Install bridge/claude dependencies first (npm ci), or supply -Commit' }
    if (Test-HarnessPortInUse $Port) { throw "Port $Port became occupied; nothing was stopped" }
    if ($Reset -and [IO.Directory]::Exists($InstanceHome)) {
        # Reset only the marked layout's instance subtree; Directory.Delete does not traverse junctions.
        RejectLink $InstanceHome
        [IO.Directory]::Delete($InstanceHome, $true)
    }
    New-Item -ItemType Directory -Path $InstanceHome -Force | Out-Null
    $configPath = Join-Path $InstanceHome 'config.json'
    foreach ($path in @($configPath,(Join-Path $InstanceHome 'data'),(Join-Path $InstanceHome 'auth.key'))) { RejectLink $path }
    if (Test-Path -LiteralPath $configPath -PathType Leaf) {
        $config = Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json
        $lan = $config.PSObject.Properties['lan']
        if ($lan -and $lan.Value -and $lan.Value.PSObject.Properties['enabled'] -and $lan.Value.enabled) { throw 'Acceptance must be loopback only; turn off LAN in the acceptance config or use -Reset' }
    }
    RemoveOldRuns
    $run = [Guid]::NewGuid().ToString('N')
    $runDir = Join-Path $Runs $run
    New-Item -ItemType Directory -Path $runDir -Force | Out-Null
    Copy-Item -LiteralPath $exe -Destination (Join-Path $runDir 'harness.exe')
    Copy-Item -LiteralPath $dist -Destination (Join-Path $runDir 'dist') -Recurse
    if (Test-HarnessPortInUse $Port) { throw "Port $Port became occupied; nothing was stopped" }
    $desc = [pscustomobject]@{exe=(Join-Path $runDir 'harness.exe'); working_dir=$source; arguments=(@('serve','--no-open','--port',"$Port",'--auth-dir',(QuoteArg $InstanceHome),'--data-dir',(QuoteArg (Join-Path $InstanceHome 'data')),'--web-dist',(QuoteArg (Join-Path $runDir 'dist'))) -join ' ')}
    $state = [pscustomobject]@{run=$run; port=$Port; pid=$null; ticks=$null; commit=$hash}
    SaveState $state
    $oldHome = $env:HARNESS_HOME
    $oldPort = $env:HARNESS_PORT
    $starting = $true
    $timer = [Diagnostics.Stopwatch]::StartNew()
    try {
        $env:HARNESS_HOME = $InstanceHome
        $env:HARNESS_PORT = "$Port"
        $running = Start-HarnessInstance $desc (Join-Path $runDir 'serve')
    } finally { $env:HARNESS_HOME = $oldHome; $env:HARNESS_PORT = $oldPort }
    $state.pid = $running.id
    $state.ticks = $running.ticks
    SaveState $state
    $health = Wait-HarnessHealth $running $Port $StartupTimeoutSeconds $hash
    $timer.Stop()
    Assert-HarnessListener $running $Port
    Write-Host "Acceptance http://127.0.0.1:$Port (PID $($running.id), build $($health.backend_commit), start-to-health $($timer.ElapsedMilliseconds) ms)"
    Write-Host "Data/auth: $InstanceHome; logs: $runDir"
} catch {
    Write-Host "Acceptance failed: $($_.Exception.Message)"
    if (Get-Variable starting -ErrorAction SilentlyContinue) {
        try { StopOwned $state } catch { Write-Host "Acceptance cleanup failed: $($_.Exception.Message)" }
    }
    exit 1
} finally { if ($lock) { $lock.Dispose() } }
