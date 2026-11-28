# Shared Windows instance helpers. Dot-source from deploy.ps1 or acceptance.ps1.
function QuoteArg([string]$Value) {
    if ($Value.Contains('"') -or $Value.Contains([char]10) -or $Value.Contains([char]13)) { throw 'Quotes/newlines are not supported in paths/arguments' }
    return '"' + $Value.TrimEnd('\') + '"'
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
function Invoke-HarnessSmoke([int]$InstancePort, [string]$HomeDirectory) {
    & node (Join-Path $PSScriptRoot 'instance-smoke.mjs') "$InstancePort" (Join-Path $HomeDirectory 'auth.key') | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Headless smoke failed (exit $LASTEXITCODE)" }
}
