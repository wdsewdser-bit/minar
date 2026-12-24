# 按部署记录启动/关闭/查看正式 Harness 服务（桌面 bat 调用）。
# Start/stop/status the deployed Harness release recorded in deploy-state-<port>.json.
param(
    [Parameter(Mandatory=$true, Position=0)][ValidateSet('start','stop','status')][string]$Action,
    [int]$Port = 8787,
    [string]$HarnessHome = (Join-Path $env:USERPROFILE '.harness'),
    [switch]$Detached   # internal: set on the rerun outside the caller's job object
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'instance-tools.ps1')

# 托管（keeper）启动/停止直接复用 deploy.ps1 里的同名函数（deploy.ps1 是脚本，不能 dot-source，故按名字取函数定义）。
# Managed start/stop reuse deploy.ps1's own functions verbatim, loaded by name from its AST. Neither backs up anything.
$Utf8 = New-Object Text.UTF8Encoding($false)
$RunId = "service-$([DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfff'))-$Port-$([Guid]::NewGuid().ToString('N').Substring(0,8))"
$StatePath = Join-Path $HarnessHome "deploy-state-$Port.json"
$DryRun = $false
$SmokeTimeoutSeconds = 90
$deployAst = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'deploy.ps1'), [ref]$null, [ref]$null)
foreach ($name in @('Log','JsonWrite','LockFile','OptionValue','CanonicalPath','ResolveKeeperRelease','KeeperEndpoint','InvokeKeeper',
        'InspectManaged','InspectCurrent','HasKeeperProtocol','KeeperLaunchDescriptor','RunningKeeper','StartRelease',
        'WaitManagedOwner','WaitReleaseHealth','SaveDeployment','StopOwned')) {
    $fn = $deployAst.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
    if (!$fn) { throw "deploy.ps1 no longer defines $name; update harness-service.ps1" }
    Invoke-Expression $fn.Extent.Text
}

function Say([string]$Message) { Write-Host $Message }
function ReadState {
    $path = Join-Path $HarnessHome "deploy-state-$Port.json"
    if (!(Test-Path -LiteralPath $path)) { throw "找不到部署记录 $path，请先用 scripts\deploy.ps1 部署" }
    $state = Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json
    if (!$state.current -or !(Test-Path -LiteralPath $state.current.exe)) { throw "部署记录里的可执行文件不存在：$($state.current.exe)" }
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
    try {
        $request = [Net.HttpWebRequest]::Create("http://127.0.0.1:$Port/healthz")
        $request.Proxy = $null; $request.Timeout = 2000
        $response = $request.GetResponse()
        try { $reader = New-Object IO.StreamReader($response.GetResponseStream()); return ($reader.ReadToEnd() | ConvertFrom-Json) } finally { $response.Dispose() }
    } catch { return $null }
}
function ShowStatus($owners) {
    if ($owners.Count -eq 0) { Say "Harness ($Port) 未运行"; return }
    foreach ($o in $owners) { Say "端口 $Port 由 PID $($o.id) $($o.name) 占用：$($o.exe)" }
    $h = Health
    if ($h -and $h.ok) { Say "健康检查正常，版本 $($h.backend_commit)" } else { Say '健康检查未通过' }
}

$owners = @(Owners)
switch ($Action) {
    'status' { ShowStatus $owners }
    'start' {
        if ($owners.Count -gt 0) { Say '已经在运行，不重复启动。'; ShowStatus $owners; break }
        $detachedExit = Invoke-HarnessOutsideJob $PSCommandPath $PSBoundParameters (Join-Path $HarnessHome 'logs')
        if ($null -ne $detachedExit) { exit $detachedExit }
        $lock = LockFile (Join-Path $HarnessHome 'deploy.lock')   # never race a deployment
        try {
            $state = ReadState
            $desc = $state.current
            if (HasKeeperProtocol $desc) {
                Say "托管启动（keeper）$($desc.exe)"
                $running = StartRelease $desc -AsManaged
                try { $running = WaitReleaseHealth $running $desc }
                catch { StopOwned $running; throw }
                SaveDeployment $desc $state.previous $running
                $health = Health
                Say "已启动：keeper PID $($running.keeper.id)，服务 PID $($running.id)，版本 $($health.backend_commit)"
            } else {
                # Older cold-only release: no keeper protocol, ordinary serve.
                Wait-HarnessPortBindable $Port
                $stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmss')
                $logBase = Join-Path $HarnessHome "logs/$Port-$($desc.commit.Substring(0,[Math]::Min(12,$desc.commit.Length)))-manual-$stamp"
                Say "启动（无 keeper 协议，普通模式）$($desc.exe)"
                $running = Start-HarnessInstance $desc $logBase
                $health = Wait-HarnessHealth $running $Port 60 (Get-HarnessBuildId $desc)
                Say "已启动：PID $($running.id)，版本 $($health.backend_commit)"
                Say "本机 http://127.0.0.1:$Port    日志 $logBase.err"
            }
        } finally { $lock.Dispose() }
    }
    'stop' {
        if ($owners.Count -eq 0) { Say "Harness ($Port) 本来就没在运行。"; break }
        $lock = LockFile (Join-Path $HarnessHome 'deploy.lock')   # never race a deployment
        try {
            $state = ReadState
            # Same identity checks as deploy.ps1 (keeper ticks/status, brain parentage, data dir); refuses anything unrecognised.
            $owner = InspectCurrent $state
            if (!$owner) { Say "Harness ($Port) 本来就没在运行。" }
            else {
                $what = if (RunningKeeper $owner) { "keeper PID $($owner.keeper.id)" } else { "PID $($owner.id)" }
                Say "正常关闭 $what（含子进程）"
                StopOwned $owner
                # Keep the recorded keeper so the next deployment still treats this home as managed; only mark it stopped.
                $now = [DateTime]::UtcNow.ToString('o')
                JsonWrite $StatePath ([ordered]@{current=$state.current; previous=$state.previous; process_id=$null;
                    keeper=$(if ($state.PSObject.Properties['keeper']) {$state.keeper} else {$null}); changed_at=$now; stopped_at=$now})
                Say "Harness ($Port) 已关闭"
            }
        } finally { $lock.Dispose() }
    }
}
