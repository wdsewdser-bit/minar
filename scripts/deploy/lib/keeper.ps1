function NewReleaseDescriptor([string]$Hash, [string]$dir) {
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
    if ($State -and $State.PSObject.Properties['keeper'] -and $State.keeper) {
        $keeperProcess = Get-Process -Id $State.keeper.id -ErrorAction SilentlyContinue
        # After a restart of the computer another program can have this number. The path comes first: Windows shows
        # neither the path nor the start time of a program of another user.
        $keeperCim = if ($keeperProcess) { Get-CimInstance Win32_Process -Filter "ProcessId=$($State.keeper.id)" }
        if ($keeperCim -and $keeperCim.ExecutablePath -ieq $State.keeper.exe -and
            $keeperProcess.StartTime.ToUniversalTime().Ticks -eq $State.keeper.ticks) {
            return InspectManaged $State $keeperProcess
        }
        if (@(Get-HarnessListenerIds $Port).Count) { throw 'Recorded keeper is gone but the listener is occupied' }
        return $null
    }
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
function StopOwned($Owner) {
    if (!$Owner) { return }
    $stray = if ($Owner.PSObject.Properties['stray']) { $Owner.stray } else { $null }
    $keeper = RunningKeeper $Owner
    if ($keeper) { $Owner = $keeper }
    $p = Get-Process -Id $Owner.id -ErrorAction SilentlyContinue
    if (!$p) { return }
    if ($p.StartTime.ToUniversalTime().Ticks -ne $Owner.ticks) { throw 'PID reused; refusing to terminate it' }
    $kind = if ($keeper) {'keeper'} else {'harness'}
    Log "Stop verified $kind PID $($Owner.id), port $Port (including its child processes)"
    & taskkill.exe /PID "$($Owner.id)" /T /F | Out-Host
    $killExit = $LASTEXITCODE
    $until = [DateTime]::UtcNow.AddSeconds(15)
    # 进程树里个别子进程可能报 "operation not supported"（正在退出的进程等），taskkill 返回 255；
    # 只要主进程已退出、端口已释放就算停止成功，否则才判失败。
    # A child that cannot be terminated makes taskkill exit 255; succeed if the owner is gone and the port frees.
    while (Get-Process -Id $Owner.id -ErrorAction SilentlyContinue) {
        if ([DateTime]::UtcNow -gt $until) { throw "taskkill.exe returned $killExit but PID $($Owner.id) is still running" }
        Start-Sleep -Milliseconds 100
    }
    if ($killExit -ne 0) { Log "taskkill exit $killExit, but PID $($Owner.id) has exited; continuing" }
    if ($stray) {
        # Stopped after the keeper so it cannot be relaunched in between.
        $s = Get-Process -Id $stray.id -ErrorAction SilentlyContinue
        if ($s) {
            if ($s.StartTime.ToUniversalTime().Ticks -ne $stray.ticks) { throw 'PID reused; refusing to terminate it' }
            Log "Stop unresponsive release process PID $($stray.id) holding port $Port"
            & taskkill.exe /PID "$($stray.id)" /T /F | Out-Host
            while (Get-Process -Id $stray.id -ErrorAction SilentlyContinue) {
                if ([DateTime]::UtcNow -gt $until) { throw "PID $($stray.id) is still running after taskkill" }
                Start-Sleep -Milliseconds 100
            }
        }
    }
    while (Test-HarnessPortInUse $Port) {
        if ([DateTime]::UtcNow -gt $until) { throw "Port $Port did not become free" }
        Start-Sleep -Milliseconds 100
    }
}
function KeeperEndpoint {
    # Same home and port always use the same local keeper endpoint.
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $id = [BitConverter]::ToString($sha.ComputeHash($Utf8.GetBytes($HarnessHome.ToUpperInvariant()))).Replace('-','').Substring(0,20) }
    finally { $sha.Dispose() }
    return "\\.\pipe\minar-deploy-$Port-$id"
}
function InvokeKeeper([string]$Exe, [string[]]$Arguments) {
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $Exe
    $info.Arguments = ($Arguments | ForEach-Object { QuoteArg $_ }) -join ' '
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = $Utf8
    $info.StandardErrorEncoding = $Utf8
    $p = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $p.StandardOutput.ReadToEndAsync()
        $stderr = $p.StandardError.ReadToEndAsync()
        if (!$p.WaitForExit(5000)) { $p.Kill(); throw 'Keeper request timed out' }
        if ($p.ExitCode -ne 0) { throw "Keeper request failed: $($stderr.GetAwaiter().GetResult().Trim())" }
        $result = $stdout.GetAwaiter().GetResult() | ConvertFrom-Json
        if (!$result -or $result.ok -ne $true) { throw 'Invalid keeper response' }
        return $result
    } finally { $p.Dispose() }
}
function ResolveKeeperRelease([string]$CommitHash, [string]$Directory, $Remembered) {
    if ($CommitHash -notmatch '^[a-f0-9]{40}$' -or ![IO.Path]::IsPathRooted($Directory)) {
        throw 'Keeper returned an invalid brain release identity'
    }
    $meta = Get-Content -LiteralPath (Join-Path $Directory 'deploy-release.json') -Raw | ConvertFrom-Json
    if ($meta.commit -ne $CommitHash) { throw 'Keeper release identity disagrees with staged manifest' }
    if ($Remembered -and $Remembered.commit -eq $CommitHash -and $Remembered.release -ieq $Directory) { return $Remembered }
    return NewReleaseDescriptor $CommitHash $Directory
}
function CanonicalPath([string]$Path) {
    # The keeper reports std::fs::canonicalize paths: junctions, symlinks, subst and mapped drives resolved.
    if (!('Harness.Native.FinalPath' -as [type])) {
        Add-Type -Namespace Harness.Native -Name FinalPath -MemberDefinition '[DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] public static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(string name,uint access,uint share,IntPtr security,uint disposition,uint flags,IntPtr template); [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] public static extern uint GetFinalPathNameByHandleW(Microsoft.Win32.SafeHandles.SafeFileHandle file,System.Text.StringBuilder path,uint size,uint flags);'
    }
    # No access rights, share all, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS (directories too).
    $handle = [Harness.Native.FinalPath]::CreateFileW($Path, 0, 7, [IntPtr]::Zero, 3, 0x02000000, [IntPtr]::Zero)
    if ($handle.IsInvalid) { throw "Cannot open $Path to resolve its final path" }
    try {
        $buffer = New-Object Text.StringBuilder 32768
        if (![Harness.Native.FinalPath]::GetFinalPathNameByHandleW($handle, $buffer, 32768, 0)) { throw "Cannot resolve the final path of $Path" }
        $final = $buffer.ToString()
    } finally { $handle.Dispose() }
    # Same prefix stripping as harness_process::path_for_node.
    if ($final.StartsWith('\\?\UNC\')) { return '\\' + $final.Substring(8) }
    if ($final -match '^\\\\\?\\[A-Za-z]:\\') { return $final.Substring(4) }
    return $final
}
function SameRelease($Descriptor, [string]$CommitHash, $Target) {
    return ($Descriptor.commit -eq $CommitHash -and (CanonicalPath $Descriptor.release) -ieq (CanonicalPath $Target.release))
}
function InspectManaged($State, $KeeperProcess) {
    $keeper = $State.keeper
    $keeperCim = Get-CimInstance Win32_Process -Filter "ProcessId=$($keeper.id)"
    if (!$keeperCim -or $keeperCim.ExecutablePath -ine $keeper.exe -or
        $KeeperProcess.StartTime.ToUniversalTime().Ticks -ne $keeper.ticks) {
        throw 'Managed keeper identity does not match deploy state; refusing to stop it'
    }
    $status = InvokeKeeper $keeper.exe @('keeper','status',$keeper.endpoint)
    if ($status.keeper_pid -ne $keeper.id -or !$status.live_deploy_enabled) { throw 'Managed keeper status does not match deploy state' }
    $takeover = $false
    $stray = $null
    $forced = [bool](Get-Variable -Name Force -ValueOnly -ErrorAction SilentlyContinue)
    if ($status.PSObject.Properties['deployment_in_progress'] -and $status.deployment_in_progress) {
        # A hot deployment stuck after GO (committed_unconfirmed, or a brain that no longer answers
        # /healthz) must not block recovery forever. Only -Force may take it over.
        $last = if ($status.PSObject.Properties['last_deploy_status']) { [string]$status.last_deploy_status } else { '' }
        if (!$forced -or ($last -ne 'committed_unconfirmed' -and (Test-HarnessResponsive $Port))) {
            throw 'Keeper has a hot deployment in progress; cold deployment postponed'
        }
        Log "WARNING: -Force takes over a stuck hot deployment (keeper status '$last', healthz responsive: $(Test-HarnessResponsive $Port)); the whole keeper process tree will be stopped"
        $takeover = $true
    }
    $ids = @(Get-HarnessListenerIds $Port)
    $brainId = $status.brain_pid
    if ($takeover) {
        # The keeper (or its brain) cannot be trusted to answer; the whole keeper tree is stopped.
        $brainId = $null
        $current = ResolveKeeperRelease $status.last_brain_commit $status.last_brain_release $State.current
        $brainTicks = $null
    } elseif ($status.brain_pid) {
        if ($ids.Count -ne 1 -or $ids[0] -ne $status.brain_pid) { throw 'Keeper brain does not own the listener' }
        $brain = Get-CimInstance Win32_Process -Filter "ProcessId=$($status.brain_pid)"
        if (!$brain -or !$brain.ExecutablePath -or !$brain.CommandLine -or
            $brain.Name -ine 'harness.exe' -or $brain.ParentProcessId -ne $keeper.id -or
            (OptionValue $brain.CommandLine '--data-dir') -ine (Join-Path $HarnessHome 'data') -or
            (OptionValue $brain.CommandLine '--auth-dir') -ine $HarnessHome) {
            throw 'Keeper brain process identity does not match this deployment'
        }
        $directory = if ($status.PSObject.Properties['brain_release']) {$status.brain_release} else {Split-Path -Parent $brain.ExecutablePath}
        $current = ResolveKeeperRelease $status.brain_commit $directory $State.current
        if ($brain.ExecutablePath -ine $current.exe) { throw 'Keeper brain executable does not match its reported release' }
        $brainTicks = (Get-Process -Id $status.brain_pid).StartTime.ToUniversalTime().Ticks
    } else {
        if ($ids.Count -ne 0) {
            # -Force may kill a dead brain from this deployment's releases directory: a harness.exe
            # that holds the port but does not answer /healthz, unknown to the keeper and deploy state.
            $stray = $null
            if ($forced -and $ids.Count -eq 1) {
                $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$($ids[0])"
                $releases = $ReleaseRoot.TrimEnd('\','/') + [IO.Path]::DirectorySeparatorChar
                if ($proc -and $proc.Name -ieq 'harness.exe' -and $proc.ExecutablePath -and
                    $proc.ExecutablePath.StartsWith($releases, [StringComparison]::OrdinalIgnoreCase) -and
                    !(Test-HarnessResponsive $Port)) {
                    $stray = [pscustomobject]@{id=[int]$ids[0]; ticks=(Get-Process -Id $ids[0]).StartTime.ToUniversalTime().Ticks}
                    Log "WARNING: -Force will stop unresponsive release process PID $($ids[0]) that owns port $Port"
                }
            }
            if (!$stray) { throw 'An unexpected process owns the listener' }
        }
        if (!$status.PSObject.Properties['last_brain_commit']) { throw 'Managed keeper has no serving brain or recoverable release identity' }
        $current = ResolveKeeperRelease $status.last_brain_commit $status.last_brain_release $State.current
        $brainTicks = $null
    }
    $previous = $null
    if ($status.PSObject.Properties['previous_brain_commit'] -and $status.previous_brain_commit) {
        $previous = ResolveKeeperRelease $status.previous_brain_commit $status.previous_brain_release $State.previous
    } elseif ($State.current.commit -eq $current.commit) {
        $previous = $State.previous
    }
    # An older keeper may verify the listener without reporting hot history.
    # If it disagrees with state and supplies no predecessor, don't guess rollback.
    return [pscustomobject]@{id=$keeper.id; ticks=$keeper.ticks; descriptor=$current; previous=$previous;
        keeper=$keeper; brain_id=$brainId; brain_ticks=$brainTicks; stray=$stray;
        keeper_writes_deploy_state=($status.PSObject.Properties['keeper_writes_deploy_state'] -and $status.keeper_writes_deploy_state)}
}
function HasKeeperProtocol($Desc) {
    $manifest = Join-Path $Desc.release 'deploy-release.json'
    if (!(Test-Path -LiteralPath $manifest)) { return $false }
    $meta = Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json
    return ($meta.commit -eq $Desc.commit -and $meta.PSObject.Properties['hot_protocol'] -and $meta.hot_protocol -gt 0)
}
function KeeperLaunchDescriptor($Desc, [string]$Endpoint, [string]$DeployStatePath = '') {
    $args = $Desc.arguments -replace '^serve\s+', '' -replace '(?:^|\s)--web-dist\s+(?:"[^"]*"|\S+)', ''
    if ($DeployStatePath) { $args += " --deploy-state $(QuoteArg $DeployStatePath)" }
    return [pscustomobject]@{exe=$Desc.exe; working_dir=$Desc.working_dir;
        arguments="keeper run $(QuoteArg $Endpoint) --brain $(QuoteArg $Desc.release) -- $args"}
}
function RunningKeeper($Running) {
    if ($Running -and $Running.PSObject.Properties['keeper']) { return $Running.keeper }
    return $null
}
function StartRelease($Desc, [switch]$AsManaged) {
    if (Test-HarnessPortInUse $Port) { throw "Port $Port became occupied; refusing to start" }
    if (!$DryRun) { Wait-HarnessPortBindable $Port }
    $logBase = Join-Path $HarnessHome "logs/$Port-$($Desc.commit.Substring(0,[Math]::Min(12,$Desc.commit.Length)))-$RunId-$([Guid]::NewGuid().ToString('N').Substring(0,6))"
    $launch = if ($AsManaged) {
        # Older rollback releases can still start managed without the new flag.
        $helpText = & $Desc.exe keeper --help
        if ($LASTEXITCODE -ne 0) { throw 'Could not read keeper launch options' }
        $deployStatePath = if (($helpText -join "`n") -match '--deploy-state <file>') { $StatePath } else { '' }
        KeeperLaunchDescriptor $Desc (KeeperEndpoint) $deployStatePath
    } else { $Desc }
    $running = Start-HarnessInstance $launch $logBase
    if ($AsManaged) {
        $keeper = [pscustomobject]@{id=$running.id; ticks=$running.ticks; exe=$launch.exe; endpoint=(KeeperEndpoint)}
        $running | Add-Member -NotePropertyName keeper -NotePropertyValue $keeper
    }
    Log "Started PID $($running.id); logs: $logBase.out / .err"
    return $running
}
function WaitReleaseHealth($Started, $Desc) {
    $null = Wait-HarnessHealth $Started $Port $SmokeTimeoutSeconds (Get-HarnessBuildId $Desc)
    $keeper = RunningKeeper $Started
    if (!$keeper) { return $Started }
    $owner = WaitManagedOwner ([pscustomobject]@{keeper=$keeper;current=$Desc;previous=$null}) $keeper $Started.process
    if ($owner.descriptor.commit -ne $Desc.commit) { throw 'Unexpected managed brain release after start' }
    return [pscustomobject]@{id=$owner.brain_id; ticks=$owner.brain_ticks; stdout=$Started.stdout; stderr=$Started.stderr; keeper=$keeper}
}
function WaitManagedOwner($Recorded, $Keeper, $KeeperProcess) {
    # The listener can answer /healthz just before the keeper receives 'serving'.
    $until = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $status = InvokeKeeper $keeper.exe @('keeper','status',$keeper.endpoint)
        $busy = $status.PSObject.Properties['deployment_in_progress'] -and $status.deployment_in_progress
        if ($status.live_deploy_enabled -and $status.brain_pid -and !$busy) { break }
        if ([DateTime]::UtcNow -ge $until) { throw 'Keeper did not publish its initial serving brain' }
        Start-Sleep -Milliseconds 100
    } while ($true)
    return InspectManaged $Recorded $KeeperProcess
}
function PlanColdSlots($Owner, $State, $Target, [bool]$WasManaged, [bool]$AsManaged, [switch]$ExplicitManaged) {
    $keeper = RunningKeeper $Owner
    $prior = if ($keeper) {$Owner.previous} elseif ($State) {$State.previous} else {$null}
    $restart = if ($Owner) {$Owner.descriptor} elseif ($State) {$State.current} else {$null}
    $sameRelease = $restart -and $restart.commit -eq $Target.commit -and $restart.exe -ieq $Target.exe
    if ($sameRelease -and $Owner -and (!$keeper -or $Owner.brain_id) -and
        $WasManaged -eq $AsManaged -and !$ExplicitManaged) {
        throw 'Already current; use -Managed for an explicit managed cold restart'
    }
    if ($sameRelease -and !$Owner) { $restart = $prior }
    return @{restart=$restart; previous=$(if ($sameRelease) {$prior} else {$restart}); recoveryPrevious=$prior}
}
function SaveDeployment($Current, $Previous, $Running) {
    JsonWrite $StatePath ([ordered]@{current=$Current; previous=$Previous; process_id=$Running.id;
        keeper=(RunningKeeper $Running); changed_at=[DateTime]::UtcNow.ToString('o')})
}
function AssertHotDeploymentState($Current, $Previous, $Running) {
    $recorded = Get-Content -LiteralPath $StatePath -Raw | ConvertFrom-Json
    if ($recorded.current.commit -ne $Current.commit -or $recorded.current.release -ine $Current.release -or
        $recorded.previous.commit -ne $Previous.commit -or $recorded.previous.release -ine $Previous.release -or
        $recorded.process_id -ne $Running.id -or $recorded.keeper.id -ne $Running.keeper.id) {
        throw 'Hot deploy switched but keeper deploy state does not match the serving release; no cold fallback'
    }
}
function WaitHotResult($Keeper, $Id) {
    # Keeper's prepare/drain/ready/refusal budgets run independently of this command.
    # Worst case before a verdict: prepare 60 + fence 150 + validate 10 + detach 30 +
    # candidate attach 30 + reap 5 + previous attach 30 + confirmation 30 + grace 30 + exit 1 + healthz grace 30 = 406 s.
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        try { $status = InvokeKeeper $Keeper.exe @('keeper','status',$Keeper.endpoint,[string]$Id) }
        catch { throw "Hot deploy $Id verdict unavailable: $_; no cold fallback" }
        if ($status.deploy_id -ne $Id -or
            ($status.PSObject.Properties['keeper_pid'] -and $status.keeper_pid -ne $Keeper.id)) {
            throw "Hot deploy $Id lost its keeper identity; no cold fallback"
        }
        switch ($status.status.status) {
            'queued' { Start-Sleep -Milliseconds 250 }
            'switched' { return $status }
            'not_switched' { return $status }
            'recovery_failed' { return $status }
            'rolled_back' { return $status }
            'committed_unconfirmed' { return $status }
            default { throw "Hot deploy $Id returned an unexpected status; no cold fallback" }
        }
    } while ($clock.Elapsed.TotalSeconds -lt 450)
    throw "Hot deploy $Id verdict still unavailable after polling; query keeper status with that ID; no cold fallback"
}
