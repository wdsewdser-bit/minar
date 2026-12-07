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
        $desc = (ReadState).current
        Wait-HarnessPortBindable $Port
        $stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmss')
        $logBase = Join-Path $HarnessHome "logs/$Port-$($desc.commit.Substring(0,[Math]::Min(12,$desc.commit.Length)))-manual-$stamp"
        Say "启动 $($desc.exe)"
        $running = Start-HarnessInstance $desc $logBase
        $health = Wait-HarnessHealth $running $Port 60 $desc.commit
        Say "已启动：PID $($running.id)，版本 $($health.backend_commit)"
        Say "本机 http://127.0.0.1:$Port    日志 $logBase.err"
    }
    'stop' {
        if ($owners.Count -eq 0) { Say "Harness ($Port) 本来就没在运行。"; break }
        foreach ($o in $owners) {
            if ($o.name -ne 'harness.exe') { throw "端口 $Port 被 $($o.name)（PID $($o.id)）占用，不是 harness.exe，不动它" }
        }
        foreach ($o in $owners) {
            Say "关闭 PID $($o.id)（含子进程）"
            & taskkill.exe /PID "$($o.id)" /T /F | Out-Null
        }
        $until = [DateTime]::UtcNow.AddSeconds(15)
        while (Test-HarnessPortInUse $Port) {
            if ([DateTime]::UtcNow -gt $until) { throw "端口 $Port 15 秒内没有释放" }
            Start-Sleep -Milliseconds 200
        }
        Say "Harness ($Port) 已关闭"
    }
}
