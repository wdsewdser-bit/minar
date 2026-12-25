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
    if ($SkipCliInstall) { Log 'Skipped CLI install and User PATH update'; return }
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
