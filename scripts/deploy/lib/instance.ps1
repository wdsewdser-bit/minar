# Starting, finding and checking a server process on this computer.
# An update of the Claude desktop app ends every process in its job object, so also a service that was started from one
# of its sessions. The job does not let a child process leave: only a rerun through WMI starts outside of it.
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
        if ($value -is [Management.Automation.SwitchParameter]) {
            # powershell.exe -File knows no way to pass a switch that is off.
            if (!$value) { throw "-${name}:`$false does not work from a program that ends its processes with it. Run this in a terminal of its own." }
            "-$name"
        }
        else { "-$name $(QuoteArg (@($value) -join ','))" }
    }
    $LogDir = [IO.Path]::GetFullPath($LogDir)
    New-Item -ItemType Directory -Path $LogDir -Force | Out-Null
    $base = Join-Path $LogDir "detached-$(Get-Date -Format 'yyyyMMddTHHmmssfff')-$PID"
    $inner = "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $(QuoteArg $Script) $($arguments -join ' ') -Detached"
    # Redirect to files, never a pipe back to the caller: the service would hold the pipe open forever.
    $command = 'cmd.exe /d /s /c "chcp 65001 >nul & ' + "$inner >$(QuoteArg "$base.out") 2>$(QuoteArg "$base.err") & call echo %^errorlevel% >$(QuoteArg "$base.exit")" + '"'
    # This block replaces WMI's default environment, so the rerun sees the caller's variables
    # without secrets touching a file or a command line.
    $environment = [string[]]@([Environment]::GetEnvironmentVariables().GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" })
    $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ShowWindow=[uint16]0; EnvironmentVariables=$environment}
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$command; CurrentDirectory=[Environment]::CurrentDirectory; ProcessStartupInformation=$startup}
    if ($created.ReturnValue -ne 0) { throw "Cannot leave the caller's job object: WMI process create returned $($created.ReturnValue)" }
    # A rerun that fails at once can be gone by now, so its exit code comes from a file.
    try { $process = [Diagnostics.Process]::GetProcessById([int]$created.ProcessId) } catch [ArgumentException] { $process = $null }
    Write-Host "Running outside the caller's job object (PID $($created.ProcessId); continues if this command is interrupted). Output: $base.out / .err"
    $reader = $null
    do {
        $done = !$process -or $process.WaitForExit(500)
        if (!$reader) { $reader = Open-HarnessLog "$base.out" }
        if ($reader) { $text = $reader.ReadToEnd(); if ($text) { Write-Host -NoNewline $text } }
    } until ($done)
    if ($reader) { $reader.Dispose() }
    $reader = Open-HarnessLog "$base.err"
    if ($reader) { $text = $reader.ReadToEnd(); $reader.Dispose(); if ($text) { [Console]::Error.Write($text) } }
    if (!(Test-Path -LiteralPath "$base.exit")) { throw "The rerun ended without an exit code. Output: $base.out / .err" }
    return [int](Get-Content -LiteralPath "$base.exit" -Raw)
}
function Test-HarnessPortInUse([int]$InstancePort) {
    foreach ($endpoint in [Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners()) {
        if ($endpoint.Port -eq $InstancePort) { return $true }
    }
    return $false
}
function Wait-HarnessPortBindable([int]$InstancePort, [int]$TimeoutSeconds = 30) {
    # After a kill the port can have no listener yet still refuse bind (10013); probe with a real bind.
    $until = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ($true) {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, $InstancePort)
        try { $listener.Start(); return } catch { $last = $_.Exception.Message } finally { try { $listener.Stop() } catch {} }
        if ([DateTime]::UtcNow -gt $until) { throw "Port $InstancePort still not bindable after ${TimeoutSeconds}s: $last" }
        Start-Sleep -Milliseconds 200
    }
}
# The text that /healthz answers with status 200, or $null when no such answer comes in time. A server that is
# deadlocked holds the port and accepts connections without ever answering: a port in use is not a healthy server.
function Read-HarnessHealth([int]$InstancePort, [int]$TimeoutMs) {
    $response = $null
    try {
        $request = [Net.HttpWebRequest]::Create("http://127.0.0.1:$InstancePort/healthz")
        $request.Proxy = $null
        $request.AllowAutoRedirect = $false
        $request.Timeout = $TimeoutMs
        $request.ReadWriteTimeout = $TimeoutMs
        $response = $request.GetResponse()
        if ([int]$response.StatusCode -ne 200) { return $null }
        $reader = New-Object IO.StreamReader($response.GetResponseStream())
        try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
    } catch [Net.WebException] {
        # .NET allows two connections to an address: an error answer that stays open blocks the next requests.
        if ($_.Exception.Response) { $_.Exception.Response.Dispose() }
        return $null
    } catch {
        return $null
    } finally { if ($response) { $response.Dispose() } }
}
function Test-HarnessResponsive([int]$InstancePort, [int]$TimeoutMs = 3000) {
    return $null -ne (Read-HarnessHealth $InstancePort $TimeoutMs)
}
function Get-HarnessListenerIds([int]$InstancePort) {
    # Do not suppress provider/access errors: a failed inspection must not mean 'port free'.
    Get-NetTCPConnection -State Listen | Where-Object LocalPort -eq $InstancePort | Select-Object -ExpandProperty OwningProcess -Unique
}
function Start-HarnessInstance($Descriptor, [string]$LogBase) {
    # Strip host Claude Code env (entrypoint, session id, messaging pipe) so children are not mistaken for the host session.
    $saved = @{}
    foreach ($item in @(Get-ChildItem Env: | Where-Object { $_.Name -match '^CLAUDE' })) {
        $saved[$item.Name] = $item.Value
        Remove-Item -LiteralPath "Env:$($item.Name)"
    }
    try {
        $p = Start-Process -FilePath $Descriptor.exe -ArgumentList $Descriptor.arguments -WorkingDirectory $Descriptor.working_dir -WindowStyle Hidden -RedirectStandardOutput "$LogBase.out" -RedirectStandardError "$LogBase.err" -PassThru
        $null = $p.Handle   # keeps ExitCode readable after exit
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
        $text = Read-HarnessHealth $InstancePort 500
        if ($text) {
            $health = $text | ConvertFrom-Json
            if ($health.ok -eq $true -and $health.protocol_major -eq 1) {
                if ($ExpectedCommit -and $health.backend_commit -ne $ExpectedCommit) {
                    throw "Health build mismatch: expected $ExpectedCommit, got $($health.backend_commit)"
                }
                return $health
            }
        }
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
# -Light: only health and sign-in, in less than half a second.
function Invoke-HarnessSmoke([int]$InstancePort, [string]$HomeDirectory, [string]$ExpectedCommit = '', [switch]$RequireClaudeReady = $true, [switch]$Light) {
    $smokeArgs = @((Join-Path $PSScriptRoot '../smoke.mjs'), "$InstancePort", (Join-Path $HomeDirectory 'auth.key'))
    if ($ExpectedCommit) { $smokeArgs += $ExpectedCommit }
    if ($Light) { $smokeArgs += '--light' } elseif (!$RequireClaudeReady) { $smokeArgs += '--skip-claude-ready' }
    & node @smokeArgs | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Headless smoke failed (exit $LASTEXITCODE)" }
}
