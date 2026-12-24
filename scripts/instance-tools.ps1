# Shared Windows instance helpers. Dot-source from deploy.ps1, harness-service.ps1 or acceptance.ps1.
function QuoteArg([string]$Value) {
    if ($Value.Contains('"') -or $Value.Contains([char]10) -or $Value.Contains([char]13)) { throw 'Quotes/newlines are not supported in paths/arguments' }
    return '"' + $Value.TrimEnd('\') + '"'
}
# Claude 桌面版自动更新会结束它自己作业对象里的进程，从会话里冷启动的服务因此一起停掉；
# 该作业不允许子进程脱离，只能经 WMI 在作业外重跑整个脚本。
# A desktop app update takes down everything in its job object, which forbids breakaway.
function Test-HarnessInJob {
    if ($env:OS -ne 'Windows_NT') { return $false }
    if (!('Harness.Native.Job' -as [type])) {
        Add-Type -Namespace Harness.Native -Name Job -MemberDefinition '[DllImport("kernel32.dll", SetLastError=true)] public static extern bool IsProcessInJob(IntPtr process, IntPtr job, out bool result);'
    }
    $inJob = $false
    if (![Harness.Native.Job]::IsProcessInJob([Diagnostics.Process]::GetCurrentProcess().Handle, [IntPtr]::Zero, [ref]$inJob)) { throw 'IsProcessInJob failed' }
    return $inJob
}
function Open-HarnessLog([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { return $null }
    # The started service inherits the write handle and keeps it, so share both ways.
    return New-Object IO.StreamReader([IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite'), [Text.Encoding]::UTF8)
}
# Returns $null when the caller should carry on in this process, otherwise the exit code of the rerun.
# The calling script must declare a [switch]$Detached parameter.
function Invoke-HarnessOutsideJob([string]$Script, $Bound, [string]$LogDir) {
    if ($Bound.ContainsKey('Detached') -or !(Test-HarnessInJob)) { return $null }
    $arguments = foreach ($name in $Bound.Keys) {
        $value = $Bound[$name]
        if ($value -is [Management.Automation.SwitchParameter]) { if ($value) { "-$name" } }
        else { "-$name $(QuoteArg (@($value) -join ','))" }
    }
    $LogDir = [IO.Path]::GetFullPath($LogDir)
    New-Item -ItemType Directory -Path $LogDir -Force | Out-Null
    $base = Join-Path $LogDir "detached-$(Get-Date -Format 'yyyyMMddTHHmmssfff')-$PID"
    $inner = "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $(QuoteArg $Script) $($arguments -join ' ') -Detached"
    # Redirect to files, never a pipe back to the caller: the service would hold the pipe open forever.
    $command = 'cmd.exe /d /s /c "chcp 65001 >nul & ' + "$inner >$(QuoteArg "$base.out") 2>$(QuoteArg "$base.err")" + '"'
    # This block replaces WMI's default environment, so the rerun sees the caller's variables
    # without secrets touching a file or a command line.
    $environment = [string[]]@([Environment]::GetEnvironmentVariables().GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" })
    $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ShowWindow=[uint16]0; EnvironmentVariables=$environment}
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$command; CurrentDirectory=[Environment]::CurrentDirectory; ProcessStartupInformation=$startup}
    if ($created.ReturnValue -ne 0) { throw "Cannot leave the caller's job object: WMI process create returned $($created.ReturnValue)" }
    $process = [Diagnostics.Process]::GetProcessById([int]$created.ProcessId)
    $null = $process.Handle   # keeps ExitCode readable after exit
    Write-Host "Running outside the caller's job object (PID $($process.Id); continues if this command is interrupted). Output: $base.out / .err"
    $reader = $null
    do {
        $done = $process.WaitForExit(500)
        if (!$reader) { $reader = Open-HarnessLog "$base.out" }
        if ($reader) { $text = $reader.ReadToEnd(); if ($text) { Write-Host -NoNewline $text } }
    } until ($done)
    if ($reader) { $reader.Dispose() }
    $reader = Open-HarnessLog "$base.err"
    if ($reader) { $text = $reader.ReadToEnd(); $reader.Dispose(); if ($text) { [Console]::Error.Write($text) } }
    return $process.ExitCode
}
function Test-HarnessPortInUse([int]$InstancePort) {
    foreach ($endpoint in [Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners()) {
        if ($endpoint.Port -eq $InstancePort) { return $true }
    }
    return $false
}
function Wait-HarnessPortBindable([int]$InstancePort, [int]$TimeoutSeconds = 30) {
    # 旧进程被杀后，端口可能已无监听者但短时间内仍拒绝绑定（WSAEACCES 10013），这里用真实绑定探测。
    # After a kill the port can have no listener yet still refuse bind (10013); probe with a real bind.
    $until = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ($true) {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, $InstancePort)
        try { $listener.Start(); return } catch { $last = $_.Exception.Message } finally { try { $listener.Stop() } catch {} }
        if ([DateTime]::UtcNow -gt $until) { throw "Port $InstancePort still not bindable after ${TimeoutSeconds}s: $last" }
        Start-Sleep -Milliseconds 200
    }
}
function Test-HarnessResponsive([int]$InstancePort, [int]$TimeoutMs = 3000) {
    # One real /healthz request with a hard timeout. A brain that holds the port but is
    # deadlocked accepts the connection and never answers, so a bound port is not health.
    $response = $null
    try {
        $request = [Net.HttpWebRequest]::Create("http://127.0.0.1:$InstancePort/healthz")
        $request.Proxy = $null
        $request.AllowAutoRedirect = $false
        $request.Timeout = $TimeoutMs
        $request.ReadWriteTimeout = $TimeoutMs
        $response = $request.GetResponse()
        return ([int]$response.StatusCode -eq 200)
    } catch {
        if ($_.Exception.Response) { $_.Exception.Response.Dispose() }
        return $false
    } finally { if ($response) { $response.Dispose() } }
}
function Get-HarnessListenerIds([int]$InstancePort) {
    # Do not suppress provider/access errors: a failed inspection must not mean 'port free'.
    Get-NetTCPConnection -State Listen | Where-Object LocalPort -eq $InstancePort | Select-Object -ExpandProperty OwningProcess -Unique
}
function Start-HarnessInstance($Descriptor, [string]$LogBase) {
    # 从 Claude Code 会话里启动时，会继承宿主的 CLAUDE_* 变量（入口、会话 ID、消息管道等），
    # 导致 Harness 拉起的 claude.exe 冒充宿主会话。启动前临时移除，启动后恢复。
    # Strip host Claude Code env (entrypoint, session id, messaging pipe) so children are not mistaken for the host session.
    $saved = @{}
    foreach ($item in @(Get-ChildItem Env: | Where-Object { $_.Name -match '^CLAUDE' })) {
        $saved[$item.Name] = $item.Value
        Remove-Item -LiteralPath "Env:$($item.Name)"
    }
    try {
        $p = Start-Process -FilePath $Descriptor.exe -ArgumentList $Descriptor.arguments -WorkingDirectory $Descriptor.working_dir -WindowStyle Hidden -RedirectStandardOutput "$LogBase.out" -RedirectStandardError "$LogBase.err" -PassThru
    } finally {
        foreach ($name in $saved.Keys) { Set-Item -LiteralPath "Env:$name" -Value $saved[$name] }
    }
    return [pscustomobject]@{id=$p.Id; ticks=$p.StartTime.ToUniversalTime().Ticks; process=$p; stdout="$LogBase.out"; stderr="$LogBase.err"}
}
# disk-check.ps1 keeps the releases of every home in this list. Call it while holding the release lock.
function Register-HarnessHome([string]$ReleaseRoot, [string]$HarnessHome) {
    $list = Join-Path $ReleaseRoot '.homes'
    if ((Test-Path -LiteralPath $list -PathType Leaf) -and [IO.File]::ReadAllLines($list) -contains $HarnessHome) { return }
    [IO.File]::AppendAllText($list, $HarnessHome + [Environment]::NewLine)
}
# The backend_commit that the executable of a release reports. The keeper and the deploy state name a dev build
# (hot-dev.ps1) by the commit it was made on, but its executable reports its own stamp.
function Get-HarnessBuildId($Descriptor) {
    $manifest = Join-Path $Descriptor.release 'deploy-release.json'
    if (Test-Path -LiteralPath $manifest -PathType Leaf) {
        $meta = Get-Content -LiteralPath $manifest -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($meta.PSObject.Properties['dev_build'] -and $meta.dev_build) { return [string]$meta.dev_stamp }
    }
    return [string]$Descriptor.commit
}
function Wait-HarnessHealth($Running, [int]$InstancePort, [int]$TimeoutSeconds, [string]$ExpectedCommit = '') {
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        $Running.process.Refresh()
        if ($Running.process.HasExited) { throw "Process exited ($($Running.process.ExitCode)); see $($Running.stderr)" }
        $uri = "http://127.0.0.1:$InstancePort/healthz"
        $response = $null
        try {
            $request = [Net.HttpWebRequest]::Create($uri)
            $request.Proxy = $null
            $request.AllowAutoRedirect = $false
            $request.Timeout = 500
            $request.ReadWriteTimeout = 500
            $response = $request.GetResponse()
            if ([int]$response.StatusCode -eq 200) {
                $reader = New-Object IO.StreamReader($response.GetResponseStream())
                try { $health = $reader.ReadToEnd() | ConvertFrom-Json } finally { $reader.Dispose() }
                if ($health.ok -eq $true -and $health.protocol_major -eq 1) {
                    if ($ExpectedCommit -and $health.backend_commit -ne $ExpectedCommit) {
                        throw "Health build mismatch: expected $ExpectedCommit, got $($health.backend_commit)"
                    }
                    return $health
                }
            }
        } catch [Net.WebException] {
            if ($_.Exception.Response) { $_.Exception.Response.Dispose() }
        } finally { if ($response) { $response.Dispose() } }
        Start-Sleep -Milliseconds 100
    } while ($deadline.Elapsed.TotalSeconds -lt $TimeoutSeconds)
    throw "Health check timed out; see $($Running.stderr)"
}
function Assert-HarnessListener($Running, [int]$InstancePort) {
    $owners = @(Get-HarnessListenerIds $InstancePort)
    if ($owners.Count -ne 1 -or $owners[0] -ne $Running.id) { throw "Port $InstancePort is not owned exclusively by PID $($Running.id)" }
    $p = Get-Process -Id $Running.id
    if ($p.StartTime.ToUniversalTime().Ticks -ne $Running.ticks) { throw 'PID changed after readiness' }
}
function Invoke-HarnessSmoke([int]$InstancePort, [string]$HomeDirectory, [string]$ExpectedCommit = '', [switch]$RequireClaudeReady = $true) {
    $smokeArgs = @((Join-Path $PSScriptRoot 'instance-smoke.mjs'), "$InstancePort", (Join-Path $HomeDirectory 'auth.key'))
    if ($ExpectedCommit) { $smokeArgs += $ExpectedCommit }
    if (!$RequireClaudeReady) { $smokeArgs += '--skip-claude-ready' }
    & node @smokeArgs | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Headless smoke failed (exit $LASTEXITCODE)" }
}
