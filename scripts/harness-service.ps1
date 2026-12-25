# Start/stop/status the deployed Harness release recorded in deploy-state-<port>.json.
param(
    [Parameter(Mandatory=$true, Position=0)][ValidateSet('start','stop','status')][string]$Action,
    [int]$Port = 8787,
    [string]$HarnessHome = (Join-Path $env:USERPROFILE '.harness'),
    [switch]$Detached   # internal: set on the rerun outside the caller's job object
)
$ErrorActionPreference = 'Stop'
foreach ($part in @('common','instance','keeper')) { . (Join-Path $PSScriptRoot "deploy/lib/$part.ps1") }

# What the functions of deploy/lib read from the script that loads them.
$Utf8 = New-Object Text.UTF8Encoding($false)
$RunId = "service-$(Get-Date -Format 'yyyyMMddTHHmmssfff')-$Port-$([Guid]::NewGuid().ToString('N').Substring(0,8))"
$StatePath = Join-Path $HarnessHome "deploy-state-$Port.json"
$DryRun = $false
$Force = $false
$SmokeTimeoutSeconds = 90
$LanAddress = @()

function Say([string]$Message) { Write-Host $Message }
function ReadState {
    $path = Join-Path $HarnessHome "deploy-state-$Port.json"
    if (!(Test-Path -LiteralPath $path)) { throw "There is no record of a deployment at $path. Deploy with scripts\deploy.ps1 first." }
    $state = Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json
    if (!$state.current -or !(Test-Path -LiteralPath $state.current.exe)) { throw "The program of the recorded deployment does not exist: $($state.current.exe)" }
    return $state
}
function Owners {
    $result = @()
    foreach ($id in @(Get-HarnessListenerIds $Port)) {
        $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$id"
        $result += [pscustomobject]@{id=$id; name=$proc.Name; exe=$proc.ExecutablePath}
    }
    return $result
}
function Health {
    try { return (Read-HarnessHealth $Port 2000 | ConvertFrom-Json) } catch { return $null }
}
function ShowStatus($owners) {
    if ($owners.Count -eq 0) { Say "Minar ($Port) is not running."; return }
    foreach ($o in $owners) { Say "Port $Port is used by PID $($o.id) $($o.name): $($o.exe)" }
    $h = Health
    if ($h -and $h.ok) { Say "The health check is good, version $($h.backend_commit)" } else { Say 'The health check failed.' }
}

$owners = @(Owners)
switch ($Action) {
    'status' { ShowStatus $owners }
    'start' {
        if ($owners.Count -gt 0) { Say 'It is running already, so nothing is started.'; ShowStatus $owners; break }
        $detachedExit = Invoke-HarnessOutsideJob $PSCommandPath $PSBoundParameters (Join-Path $HarnessHome 'logs')
        if ($null -ne $detachedExit) { exit $detachedExit }
        $lock = LockFile (Join-Path $HarnessHome 'deploy.lock')   # never race a deployment
        try {
            $state = ReadState
            $desc = $state.current
            if (HasKeeperProtocol $desc) {
                Say "Starting with a keeper: $($desc.exe)"
                $running = StartRelease $desc -AsManaged
                try { $running = WaitReleaseHealth $running $desc }
                catch { StopOwned $running; throw }
                SaveDeployment $desc $state.previous $running
                $health = Health
                Say "Started: keeper PID $($running.keeper.id), server PID $($running.id), version $($health.backend_commit)"
            } else {
                # Older cold-only release: no keeper protocol, ordinary serve.
                Wait-HarnessPortBindable $Port
                $stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmss')
                $logBase = Join-Path $HarnessHome "logs/$Port-$($desc.commit.Substring(0,[Math]::Min(12,$desc.commit.Length)))-manual-$stamp"
                Say "Starting without a keeper: $($desc.exe)"
                $running = Start-HarnessInstance $desc $logBase
                $health = Wait-HarnessHealth $running $Port 60 (Get-HarnessBuildId $desc)
                Say "Started: PID $($running.id), version $($health.backend_commit)"
                Say "Open http://127.0.0.1:$Port    Log: $logBase.err"
            }
        } finally { $lock.Dispose() }
    }
    'stop' {
        if ($owners.Count -eq 0) { Say "Minar ($Port) was not running."; break }
        $lock = LockFile (Join-Path $HarnessHome 'deploy.lock')   # never race a deployment
        try {
            $state = ReadState
            # Same identity checks as deploy.ps1 (keeper ticks/status, brain parentage, data dir); refuses anything unrecognised.
            $owner = InspectCurrent $state
            if (!$owner) { Say "Minar ($Port) was not running." }
            else {
                $what = if (RunningKeeper $owner) { "keeper PID $($owner.keeper.id)" } else { "PID $($owner.id)" }
                Say "Stopping $what and its child processes"
                StopOwned $owner
                # Keep the recorded keeper so the next deployment still treats this home as managed; only mark it stopped.
                $now = [DateTime]::UtcNow.ToString('o')
                JsonWrite $StatePath ([ordered]@{current=$state.current; previous=$state.previous; process_id=$null;
                    keeper=$(if ($state.PSObject.Properties['keeper']) {$state.keeper} else {$null}); changed_at=$now; stopped_at=$now})
                Say "Minar ($Port) has stopped."
            }
        } finally { $lock.Dispose() }
    }
}
