#requires -Version 5.1
<# Unattended Windows deployment. Never deletes releases or restores data automatically. Backs up only database.sqlite (online snapshot) and only when the target release has migrations the live database has not applied (-SkipBackup disables); prunes older deploy backups beyond -Keep (default 1). #>
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true, Position=0)][ValidatePattern('^[0-9a-fA-F]{7,40}$')][string]$Commit,
    [ValidateRange(1,65535)][int]$Port = 8787,
    [switch]$DryRun,
    [switch]$StageOnly,
    [switch]$Rollback,
    [switch]$StagedRollback,
    [switch]$Managed,
    [switch]$Hot,
    [switch]$WebOnly,
    [switch]$SkipCliInstall,
    [switch]$SkipBackup,   # skip the pre-stop database snapshot even if migrations are pending (rollback to the old DB is then impossible)
    [switch]$Force,
    [switch]$Detached,   # internal: set on the rerun outside the caller's job object
    [ValidateRange(0,3600)][int]$IdleWaitSeconds = 60,
    [string]$HarnessHome = (Join-Path $env:USERPROFILE '.harness'),
    [string]$ReleaseRoot = $env:HARNESS_RELEASE_ROOT,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [ValidateRange(1,10000)][int]$Keep = 1,
    [ValidateRange(10,3600)][int]$SmokeTimeoutSeconds = 90,
    [switch]$RequireClaudeReady = $true,
    [string[]]$LanAddress = @()
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'instance-tools.ps1')
# 会冷启动服务的路径要脱离调用者的作业对象 / Cold starts must not stay in the caller's job object.
if (!$DryRun -and !$StageOnly -and !$Hot -and !$WebOnly) {
    $detachedExit = Invoke-HarnessOutsideJob $PSCommandPath $PSBoundParameters (Join-Path $HarnessHome 'logs')
    if ($null -ne $detachedExit) { exit $detachedExit }
}
if (!$WebOnly) {
    try {
        & (Join-Path $PSScriptRoot 'disk-check.ps1') -WarnThresholdGB 15 -Port $Port `
            -HarnessHome $HarnessHome -ReleasesDir $ReleaseRoot -TargetDir $TargetDir
    } catch {
        Write-Host "[$([DateTime]::UtcNow.ToString('o'))] WARNING: Disk check failed: $_" -ForegroundColor Yellow
    }
} else {
    . (Join-Path $PSScriptRoot 'deploy-web-only.ps1')
}
$env:GIT_TERMINAL_PROMPT = '0'
$env:npm_config_yes = 'true'
$env:npm_config_audit = 'false'
$env:npm_config_fund = 'false'
$Repo = Split-Path $PSScriptRoot -Parent
$HarnessHome = [IO.Path]::GetFullPath($HarnessHome)
if (!$ReleaseRoot) { $ReleaseRoot = Join-Path $HarnessHome 'releases' }
$ReleaseRoot = [IO.Path]::GetFullPath($ReleaseRoot)
if (!$TargetDir) { $TargetDir = Join-Path $ReleaseRoot '.cargo-target' }
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
$Stamp = Get-Date -Format 'yyyyMMddTHHmmssfff'
$RunId = "$Stamp-$Port-$([Guid]::NewGuid().ToString('N').Substring(0,8))"
$Utf8 = New-Object Text.UTF8Encoding($false)
$Backup = $null
$MigrationsPending = $true   # conservative until PlanPreStopBackup proves otherwise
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
# -File 传不了数组，多个地址按逗号分隔传入 / -File cannot pass arrays; accept comma-separated addresses.
$LanAddress = @($LanAddress -split ',' | Where-Object { $_ })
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
function ReadReleaseBuildCommit([string]$Exe) {
    $reported = @(& $Exe build-commit)
    if ($LASTEXITCODE -ne 0 -or $reported.Count -ne 1) {
        throw "Staged executable did not report its build commit: $Exe"
    }
    return ([string]$reported[0]).Trim()
}
function AssertReleaseBuild([string]$Hash, [string]$Directory) {
    # The target source, not a manifest or a wrong executable's exit status,
    # decides whether this is a legacy release that cannot run the local probe.
    if (!(Test-Path -LiteralPath (Join-Path $Directory 'crates/cli/src/build_identity.rs') -PathType Leaf)) {
        return
    }
    $actual = ReadReleaseBuildCommit (Join-Path $Directory 'harness.exe')
    if ($actual -cne $Hash) {
        throw "Staged executable build mismatch: expected $Hash, got $actual ($Directory)"
    }
}
function BuildRelease([string]$Hash) {
    function LinkDirOrCopy([string]$LinkPath, [string]$TargetPath) {
        if (Test-Path -LiteralPath $LinkPath) {
            $existing = Get-Item -LiteralPath $LinkPath -Force
            if (($existing.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                [IO.Directory]::Delete($LinkPath, $false)
            } else {
                [IO.Directory]::Delete($LinkPath, $true)
            }
        }
        $parent = Split-Path -Parent $LinkPath
        if ($parent) { $null = [IO.Directory]::CreateDirectory($parent) }
        $cmdLine = 'mklink /J "' + $LinkPath + '" "' + $TargetPath + '"'
        & cmd.exe /d /c $cmdLine | Out-Host
        if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $LinkPath)) { return }
        Log "WARNING: NTFS junction failed for $LinkPath -> $TargetPath; falling back to directory copy"
        Microsoft.PowerShell.Management\Copy-Item -LiteralPath $TargetPath -Destination $LinkPath -Recurse -Force
    }
    function InstallCachedNodeModules([string]$CacheName, [string]$SubDir, [string]$FallbackPrefix) {
        $lockFile = Join-Path $SubDir 'package-lock.json'
        if (!(Test-Path -LiteralPath $lockFile -PathType Leaf)) {
            Native 'npm.cmd' @('--prefix',$FallbackPrefix,'ci','--no-audit','--no-fund')
            return
        }
        $sha = [Security.Cryptography.SHA256]::Create()
        try {
            $fullSha = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($lockFile))).Replace('-','').ToLowerInvariant()
        } finally { $sha.Dispose() }
        $sha16 = $fullSha.Substring(0,16)
        $cacheRoot = Join-Path $ReleaseRoot '.deps-cache'
        $null = [IO.Directory]::CreateDirectory($cacheRoot)
        $entryDir = Join-Path $cacheRoot "$CacheName-$sha16"
        $cachedModules = Join-Path $entryDir 'node_modules'
        $readyMarker = Join-Path $entryDir '.ready'
        $entryLock = LockFile (Join-Path $cacheRoot ".lock-$CacheName-$sha16")
        try {
            if ((Test-Path -LiteralPath $readyMarker -PathType Leaf) -and (Test-Path -LiteralPath $cachedModules -PathType Container)) {
                Log "Reuse cached $CacheName node_modules ($sha16)"
            } else {
                Log "Populate $CacheName node_modules cache ($sha16)"
                if (Test-Path -LiteralPath $entryDir) { [IO.Directory]::Delete($entryDir, $true) }
                $stage = Join-Path $cacheRoot ".tmp-$CacheName-$sha16-$RunId-$([Guid]::NewGuid().ToString('N').Substring(0,6))"
                try {
                    $null = [IO.Directory]::CreateDirectory($stage)
                    foreach ($f in @('package.json','package-lock.json','.npmrc')) {
                        $srcFile = Join-Path $SubDir $f
                        if (Test-Path -LiteralPath $srcFile -PathType Leaf) {
                            Microsoft.PowerShell.Management\Copy-Item -LiteralPath $srcFile -Destination (Join-Path $stage $f) -Force
                        }
                    }
                    Native 'npm.cmd' @('--prefix',$stage,'ci','--no-audit','--no-fund')
                    if (!(Test-Path -LiteralPath (Join-Path $stage 'node_modules') -PathType Container)) {
                        throw "npm ci did not produce node_modules in $stage"
                    }
                    [IO.Directory]::Move($stage, $entryDir)
                    [IO.File]::WriteAllText($readyMarker, $fullSha, $Utf8)
                } finally {
                    if (Test-Path -LiteralPath $stage) { try { [IO.Directory]::Delete($stage, $true) } catch {} }
                }
            }
        } finally { $entryLock.Dispose() }
        LinkDirOrCopy (Join-Path $SubDir 'node_modules') $cachedModules
    }
    function GetWebTreeHash([string]$CommitHash) {
        $oldEap = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            $out = & git -C $Repo rev-parse --verify --quiet "${CommitHash}:web" 2>$null
            $exitCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $oldEap
        }
        if ($exitCode -ne 0 -or !$out) { return $null }
        $tree = ($out | Select-Object -Last 1).Trim()
        if ($tree -match '^[0-9a-f]{40}$') { return $tree }
        return $null
    }
    function TryReuseCachedWebDist([string]$TreeHash, [string]$DestDist) {
        if (!$TreeHash) { return $false }
        $cacheRoot = Join-Path $ReleaseRoot '.deps-cache'
        $entryDir = Join-Path $cacheRoot ("web-dist-" + $TreeHash.Substring(0,16))
        $cachedDist = Join-Path $entryDir 'dist'
        $readyMarker = Join-Path $entryDir '.ready'
        if (!(Test-Path -LiteralPath $readyMarker -PathType Leaf) -or !(Test-Path -LiteralPath (Join-Path $cachedDist 'index.html') -PathType Leaf)) {
            return $false
        }
        if (Test-Path -LiteralPath $DestDist) { [IO.Directory]::Delete($DestDist, $true) }
        $parent = Split-Path -Parent $DestDist
        if ($parent) { $null = [IO.Directory]::CreateDirectory($parent) }
        Microsoft.PowerShell.Management\Copy-Item -LiteralPath $cachedDist -Destination $DestDist -Recurse -Force
        Log "Reuse cached web/dist for web tree $($TreeHash.Substring(0,16))"
        return $true
    }
    function SaveCachedWebDist([string]$TreeHash, [string]$SourceDist) {
        if (!$TreeHash -or !(Test-Path -LiteralPath (Join-Path $SourceDist 'index.html') -PathType Leaf)) { return }
        $cacheRoot = Join-Path $ReleaseRoot '.deps-cache'
        $null = [IO.Directory]::CreateDirectory($cacheRoot)
        $sha16 = $TreeHash.Substring(0,16)
        $entryDir = Join-Path $cacheRoot "web-dist-$sha16"
        $readyMarker = Join-Path $entryDir '.ready'
        $entryLock = LockFile (Join-Path $cacheRoot ".lock-web-dist-$sha16")
        try {
            if (Test-Path -LiteralPath $readyMarker -PathType Leaf) { return }
            if (Test-Path -LiteralPath $entryDir) { [IO.Directory]::Delete($entryDir, $true) }
            $stage = Join-Path $cacheRoot ".tmp-web-dist-$sha16-$RunId-$([Guid]::NewGuid().ToString('N').Substring(0,6))"
            try {
                $null = [IO.Directory]::CreateDirectory($stage)
                Microsoft.PowerShell.Management\Copy-Item -LiteralPath $SourceDist -Destination (Join-Path $stage 'dist') -Recurse -Force
                [IO.Directory]::Move($stage, $entryDir)
                [IO.File]::WriteAllText($readyMarker, $TreeHash, $Utf8)
            } finally {
                if (Test-Path -LiteralPath $stage) { try { [IO.Directory]::Delete($stage, $true) } catch {} }
            }
        } finally { $entryLock.Dispose() }
    }
    $dir = Join-Path $ReleaseRoot $Hash.Substring(0,12)
    $manifest = Join-Path $dir 'deploy-release.json'
    if (Test-Path -LiteralPath $dir) {
        if (!(Test-Path -LiteralPath $manifest)) { throw "Incomplete release retained at $dir; inspect it and use a different ReleaseRoot (nothing is deleted automatically)" }
        $meta = Get-Content -Raw -LiteralPath $manifest | ConvertFrom-Json
        if ($meta.commit -ne $Hash) { throw "Release hash collision: $dir" }
        AssertReleaseBuild $Hash $dir
        Log "Reuse immutable release $dir"
    } else {
        Log "Build $Hash while old service stays up"
        # Cargo releases its internal lock before returning. A different home
        # and release root may share this target, so protect the copy as well.
        # Acquire before creating the worktree; contention must leave a stage retryable.
        $null = [IO.Directory]::CreateDirectory($TargetDir)
        $buildLock = LockFile (Join-Path $TargetDir '.minar-deploy-build.lock')
        try {
            Native 'git' @('-C',$Repo,'worktree','add','--detach',$dir,$Hash)
            Push-Location $dir
            try {
                InstallCachedNodeModules 'bridge-claude' (Join-Path $dir 'bridge/claude') 'bridge/claude'
                $webTreeHash = GetWebTreeHash $Hash
                $webDist = Join-Path $dir 'web/dist'
                if (!(TryReuseCachedWebDist $webTreeHash $webDist)) {
                    InstallCachedNodeModules 'web' (Join-Path $dir 'web') 'web'
                    Native 'npm.cmd' @('--prefix','web','run','build')
                    SaveCachedWebDist $webTreeHash $webDist
                }
            } finally { Pop-Location }
            # Compile from one reused checkout so cargo's fingerprints and incremental cache survive
            # between deploys; a per-release path made every deploy rebuild all workspace crates.
            # At runtime the service finds bridge scripts relative to its working dir (the release).
            $buildSrc = Join-Path $TargetDir 'deploy-src'
            if (Test-Path -LiteralPath (Join-Path $buildSrc '.git')) {
                Native 'git' @('-C',$buildSrc,'checkout','--quiet','--detach','--force',$Hash)
                Native 'git' @('-C',$buildSrc,'clean','-fdq')
            } else {
                if (Test-Path -LiteralPath $buildSrc) { throw "Build checkout $buildSrc exists but is not a git worktree; remove it" }
                Native 'git' @('-C',$Repo,'worktree','prune')
                Native 'git' @('-C',$Repo,'worktree','add','--detach',$buildSrc,$Hash)
            }
            $built = (& git -C $buildSrc rev-parse HEAD | Select-Object -Last 1)
            if ($LASTEXITCODE -ne 0 -or !$built) { throw "git rev-parse failed in $buildSrc" }
            $built = $built.Trim()
            if ($built -ne $Hash) { throw "Build checkout is at $built, expected $Hash" }
            Push-Location $buildSrc
            $oldIncremental = $env:CARGO_INCREMENTAL
            try {
                # Cargo.toml sets incremental = false for release; only CARGO_INCREMENTAL overrides it.
                $env:CARGO_INCREMENTAL = '1'
                # Never launch the shared target executable (Windows locks running EXEs).
                Native 'cargo' @('build','--locked','--release','-p','harness-cli','--target-dir',$TargetDir)
                Copy-Item -LiteralPath (Join-Path $TargetDir 'release/harness.exe') -Destination (Join-Path $dir 'harness.exe')
            } finally { $env:CARGO_INCREMENTAL = $oldIncremental; Pop-Location }
        } finally { $buildLock.Dispose() }
        AssertReleaseBuild $Hash $dir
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
    }
    foreach ($required in @('harness.exe','web/dist/index.html')) {
        if (!(Test-Path -LiteralPath (Join-Path $dir $required))) { throw "Release artifact missing: $dir/$required" }
    }
    CheckBridge $dir
    return NewReleaseDescriptor $Hash $dir
}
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
    $candidate = if ($ConfiguredRoot -and $ConfiguredRoot.Trim()) { $ConfiguredRoot.Trim() } else { Join-Path $HomePath 'backups' }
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
    # Only database.sqlite (plus its WAL, which the online snapshot folds in) is copied; attachments and blobs are not.
    [long]$sourceBytes = 0
    foreach ($name in @('database.sqlite', 'database.sqlite-wal')) {
        $f = Join-Path (Join-Path $HomePath 'data') $name
        if (Test-Path -LiteralPath $f -PathType Leaf) { $sourceBytes += (Get-Item -LiteralPath $f).Length }
    }
    [long]$requiredBytes = [long][Math]::Ceiling($sourceBytes * 1.2)
    $rootPath = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($TargetBackupRoot))
    [long]$freeBytes = if ($null -ne $AvailableBytesOverride) {
        [long]$AvailableBytesOverride
    } else {
        ([IO.DriveInfo]::new($rootPath)).AvailableFreeSpace
    }
    Log ("Pre-stop backup space check on {0} (backup root {1}): database={2}, required(1.2x)={3}, available={4}" -f $rootPath, $TargetBackupRoot, (FormatByteSize $sourceBytes), (FormatByteSize $requiredBytes), (FormatByteSize $freeBytes))
    if ($freeBytes -lt $requiredBytes) {
        $enMsg = "Insufficient disk space on {0} for pre-stop backup: required {1} (database {2} * 1.2), available {3}. Clean up old backups under {4} or free disk space before deploying."
        # UTF-8 encoded Chinese message for PowerShell 5.1 compatibility without file BOM:
        $cnMsg = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('5aSH5Lu95omA5Zyo55uYIHswfSDlj6/nlKjnqbrpl7TkuI3otrPvvJrpooTorqHpnIDopoEgezF977yI5rqQ5pWw5o2uIHsyfSDnmoQgMS4yIOWAje+8ie+8jOW9k+WJjeWPr+eUqCB7M33jgILor7flhYjmuIXnkIYgezR9IOS4i+eahOaXp+Wkh+S7veaIlumHiuaUvuejgeebmOepuumXtOWQjuWGjemDqOe9suOAgg=='))
        throw (("$enMsg / $cnMsg") -f $rootPath, (FormatByteSize $requiredBytes), (FormatByteSize $sourceBytes), (FormatByteSize $freeBytes), $TargetBackupRoot)
    }
}
function CopySnapshot([string]$Destination) {
    # Database only (online SQLite snapshot, verified with quick_check); no attachments/blobs/config.
    Native 'node' @((Join-Path $PSScriptRoot 'deploy-snapshot.mjs'),$HarnessHome,$Destination,'--db-only')
}
# Decide whether the pre-stop database backup is needed. True when the target release ships migrations
# that the live database has not applied, or when that cannot be determined (conservative).
function PlanPreStopBackup($Desc) {
    $script:MigrationsPending = $true
    $live = Join-Path $HarnessHome 'data/database.sqlite'
    if (!(Test-Path -LiteralPath $live -PathType Leaf)) {
        $script:MigrationsPending = $false
        Log 'No live database.sqlite yet: nothing to back up'
        return $false
    }
    $pending = $null
    try {
        $dir = Join-Path $Desc.working_dir 'crates/store/migrations'
        $raw = & node (Join-Path $PSScriptRoot 'deploy-pending-migrations.mjs') $live $dir
        if ($LASTEXITCODE -ne 0) { throw "migration check failed: $raw" }
        $pending = @((($raw | Select-Object -Last 1) | ConvertFrom-Json).pending)
    } catch {
        Log "WARNING: cannot determine pending migrations ($_); backing up conservatively"
    }
    if ($null -eq $pending) { $needed = $true }
    elseif ($pending.Count -eq 0) { $needed = $false; $script:MigrationsPending = $false }
    else { $needed = $true; Log "Target release has $($pending.Count) migration(s) not yet applied to the live database: $($pending -join ', ')" }
    if ($SkipBackup) {
        if ($needed) { Log 'WARNING: -SkipBackup given although a backup is needed; the old release may be unable to open the migrated database and there will be no pre-deployment database to restore' }
        else { Log 'Pre-stop database backup skipped (-SkipBackup)' }
        return $false
    }
    if (!$needed) { Log 'No new migrations to run: pre-stop database backup skipped' }
    return $needed
}
# Run on the still-serving instance for an explicit downgrade. Older cold-only
# releases lack this read-only command; a missing default config is valid for serve.
function CheckRollbackTarget($Desc) {
    $data = Join-Path $HarnessHome 'data'
    $config = Join-Path $HarnessHome 'config.json'
    if (!(Test-Path -LiteralPath (Join-Path $data 'database.sqlite'))) { return }
    if (!(HasKeeperProtocol $Desc)) {
        Log 'WARNING: cold-only rollback release has no read-only preflight; DB compatibility is unverified (no snapshot will be restored)'
        return
    }
    if (!(Test-Path -LiteralPath $config)) {
        Log 'WARNING: preflight requires config.json, but cold serve can use its in-memory defaults; DB compatibility is unverified (no snapshot will be restored)'
        return
    }
    try { Native $Desc.exe @('keeper','preflight',$Desc.release,$data,$config) }
    catch { throw "Rollback target refused read-only preflight; no process stopped or data restored. $_" }
}
# Pin before the candidate can touch data. Leave unresolved failures pinned
# until an operator has reconciled any newer writes (docs/deploy-recovery.md).
function PrepareRecoveryPoint([string]$Snapshot, [int]$Seconds, [bool]$Explicit) {
    $before = Join-Path $Snapshot 'pre-stop/data/database.sqlite'
    if (!(Test-Path -LiteralPath $before -PathType Leaf)) {
        if (Test-Path -LiteralPath (Join-Path $HarnessHome 'data/database.sqlite')) {
            throw 'Missing pre-migration SQLite snapshot; no process stopped'
        }
        return $Seconds
    }
    $info = & node (Join-Path $Repo 'scripts/deploy-db-check.mjs') $before
    if ($LASTEXITCODE -ne 0) { throw 'Cannot inspect pre-stop database; no process stopped' }
    $db = $info | ConvertFrom-Json
    if ($db.pendingRebuild -and !$Explicit) { $Seconds = [Math]::Max($Seconds,600) }
    Log "Snapshot: $($db.bytes) bytes, schema $($db.version); pre-0032=$($db.pendingRebuild); cold health deadline = $Seconds s"
    [IO.File]::WriteAllText((Join-Path $Snapshot 'RECOVERY_REQUIRED'), 'See docs/deploy-recovery.md before removing this marker.')
    return $Seconds
}
function CompleteRecoveryPoint([string]$Snapshot) {
    if (!$Snapshot) { return }   # no backup was taken for this run
    $pin = Join-Path $Snapshot 'RECOVERY_REQUIRED'
    if (!(Test-Path -LiteralPath $pin)) { return }
    $before = Join-Path $Snapshot 'pre-stop/data/database.sqlite'
    $live = Join-Path $HarnessHome 'data/database.sqlite'
    $null = & node (Join-Path $Repo 'scripts/deploy-rollback-schema.mjs') $before $live
    if ($LASTEXITCODE -eq 0) { [IO.File]::Delete($pin) }
    elseif ($LASTEXITCODE -eq 2) {
        # Preserve the most recent pre-migration snapshot beyond -Keep.
        [IO.File]::Move($pin, (Join-Path $Snapshot 'PRE_MIGRATION'))
    } else {
        Log 'Could not verify both ledgers. Keeping this snapshot and any earlier pre-migration snapshot protected.'
    }
}
function AssertAutoRollbackSchema([string]$Snapshot) {
    $live = Join-Path $HarnessHome 'data/database.sqlite'
    if ($Snapshot) {
        $before = Join-Path $Snapshot 'pre-stop/data/database.sqlite'
        try {
            $reason = & node (Join-Path $Repo 'scripts/deploy-rollback-schema.mjs') $before $live
            if ($LASTEXITCODE -eq 0) { return }
        } catch { $reason = $_.Exception.Message }
    } else {
        # No snapshot: either no migration was pending (schema unchanged) or the backup was skipped/unavailable.
        $pendingFlag = Get-Variable -Name MigrationsPending -ValueOnly -ErrorAction SilentlyContinue
        if ($pendingFlag -eq $false) { Log 'No pre-stop backup and no pending migration: schema unchanged, rollback target can use the database'; return }
        $reason = 'no pre-stop backup to compare migration ledgers'
    }
    # A different ledger is not necessarily incompatible. Only the previous
    # binary can certify its own schema; never probe by starting a live writer.
    if ($Previous.PSObject.Properties['exe'] -and (Test-Path -LiteralPath $Previous.exe -PathType Leaf)) {
        try {
            Native $Previous.exe @('keeper','preflight',$Previous.release,(Join-Path $HarnessHome 'data'),(Join-Path $HarnessHome 'config.json'))
            Log 'Previous executable accepted the migrated database in read-only preflight'
            return
        } catch { $reason = "$reason; previous preflight: $_" }
    }
    throw "Manual recovery required: cannot verify that the prior release can use the current schema ($reason). Current data left intact; do NOT restore the pre-stop snapshot over later writes. Backup: $(if ($Snapshot) {$Snapshot} else {'(none taken)'})"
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
        $blockers = if ($counts.PSObject.Properties['blockers']) { $counts.blockers } else { @() }
        $named = @($blockers | Where-Object { $_ } | ForEach-Object { "session_id=$($_.session_id) job_id=$($_.job_id) kind=$($_.kind)" })
        if ($named.Count -gt 0) {
            $more = if ($counts.background_jobs -gt $named.Count) { "; +$($counts.background_jobs - $named.Count) more" } else { '' }
            $reason += "; blocking jobs: $($named -join '; ')$more"
        }
        $remaining = $budget - $clock.ElapsedMilliseconds
        if ($remaining -le 0) { throw "Active work ($reason); deployment postponed" }
        Log "Waiting for idle ($reason)"
        Start-Sleep -Milliseconds ([int][Math]::Min(1000, $remaining))
        if ($clock.ElapsedMilliseconds -ge $budget) { throw "Active work ($reason); deployment postponed" }
    } while ($true)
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
function Smoke($Running, $Release) {
    Assert-HarnessListener $Running $Port
    foreach ($file in @($Running.stdout,$Running.stderr)) {
        if ($file -and (Test-Path -LiteralPath $file)) {
            $bad = Select-String -LiteralPath $file -Pattern '(?i)\bpanic(?:ked)?\b|\bERROR\b|SDK_UNAVAILABLE_OR_NO_REWIND|claude-bridge unavailable/degraded' | Select-Object -First 1
            if ($bad) { throw "Smoke log failure: $($bad.Line) [$file]" }
        }
    }
    Invoke-HarnessSmoke $Port $HarnessHome (Get-HarnessBuildId $Release) -RequireClaudeReady:$RequireClaudeReady
    Assert-HarnessListener $Running $Port
    Log "Smoke passed: correct PID and clean startup logs"
}
# Ends the script: 0 after a verified switch, 1 for any other verdict of the keeper.
function InvokeHotDeploy($Target, $Owner, $State) {
    $keeper = RunningKeeper $Owner
    if (!$keeper -or !$Owner.brain_id) { throw '-Hot requires a running keeper created by deploy.ps1 -Managed; no cold fallback' }
    if (!$Owner.keeper_writes_deploy_state) {
        throw '-Hot requires a keeper that writes deploy state; cold-start this release once with -Managed. No cold fallback.'
    }
    if (!(HasKeeperProtocol $Target)) { throw 'Staged release is not hot-capable; no cold fallback' }
    if (SameRelease $Owner.descriptor $Target.commit $Target) { throw 'Already current; refusing a redundant hot deploy' }
    $queued = InvokeKeeper $keeper.exe @('deploy','--hot',$Target.release,'--keeper-ipc',$keeper.endpoint)
    if ($queued.status -ne 'queued' -or !$queued.deploy_id) { throw 'Invalid hot queue acknowledgement; no cold fallback' }
    Log "Hot deploy $($queued.deploy_id) queued"
    $terminal = WaitHotResult $keeper $queued.deploy_id
    ConvertTo-Json -InputObject $terminal -Compress -Depth 8 | Write-Output
    $verdict = $terminal.status
    if ($verdict.status -ne 'switched') {
        $message = "Hot deploy $($queued.deploy_id) $($verdict.status): $($verdict.reason); no cold fallback"
        WriteHistory "hot-$($verdict.status)" $message
        Log $message
        exit 1
    }
    Log "Hot deploy $($queued.deploy_id) switched"
    $verified = WaitManagedOwner $State $keeper (Get-Process -Id $keeper.id)
    if (!(SameRelease $verified.descriptor $Target.commit $Target)) {
        throw 'Hot verdict was switched, but the requested release is no longer serving; no cold fallback'
    }
    $running = [pscustomobject]@{id=$verified.brain_id; ticks=$verified.brain_ticks; keeper=$keeper; stdout=$null; stderr=$null}
    AssertHotDeploymentState $verified.descriptor $Owner.descriptor $running
    Smoke $running $Target
    InstallCli $verified.descriptor
    WriteHistory 'hot-switched'
    try { PruneDeploymentCopies } catch { Log "Old copies were not deleted (service is healthy): $_" }
    exit 0
}
# The release and state.previous are the real rollback target. Keep only one
# extra predecessor per file; retry any occupied Windows binaries next time.
function PrunePreviousCopies([string]$Path) {
    $leaf = [IO.Path]::GetFileName($Path)
    # harness-service.ps1 marks its run IDs with "service-".
    $pattern = '^' + [regex]::Escape($leaf) + '\.(?:service-)?(?<stamp>\d{8}T\d{9})-\d+-[0-9a-f]{8}\.[0-9a-f]{32}\.previous$'
    $copies = @(Get-ChildItem -LiteralPath (Split-Path -Parent $Path) -File -Filter "$leaf.*.previous" |
        Where-Object Name -match $pattern | Sort-Object { [regex]::Match($_.Name, $pattern).Groups['stamp'].Value } -Descending)
    foreach ($old in @($copies | Select-Object -Skip 1)) {
        try { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop }
        catch { Log "  could not delete $($old.FullName); will retry after next deployment: $_" }
    }
}
function PruneDeploymentCopies {
    PrunePreviousCopies $StatePath
    if (!$SkipCliInstall) { PrunePreviousCopies (Join-Path $env:USERPROFILE '.harness/bin/harness.exe') }
}
function Retention {
    # Only this port's script-generated backups are pruned; other names (manual, other ports) stay.
    $pattern = "^backup-pre-\d{8}T\d{9}-[0-9a-f]{12}-\d{8}T\d{9}-$Port-[0-9a-f]{8}$"
    $effectiveBackupRoot = if (Get-Variable -Name BackupRoot -ErrorAction SilentlyContinue) { $BackupRoot } else { $HarnessHome }
    $dirsToPrune = New-Object 'System.Collections.Generic.List[string]'
    $dirsToPrune.Add([IO.Path]::GetFullPath($effectiveBackupRoot).TrimEnd('\','/'))
    $normalizedHome = [IO.Path]::GetFullPath($HarnessHome).TrimEnd('\','/')
    if ($dirsToPrune -notcontains $normalizedHome) { $dirsToPrune.Add($normalizedHome) }
    Log "Retention: keep newest $Keep database backup(s) for port $Port; delete older ones (a new backup must have succeeded and the deployment is healthy)"
    foreach ($dirPath in $dirsToPrune) {
        if (!(Test-Path -LiteralPath $dirPath)) { continue }
        $backups = @(Get-ChildItem -LiteralPath $dirPath -Directory -Filter 'backup-pre-*' | Where-Object Name -match $pattern | Sort-Object Name -Descending)
        $lastMigration = $backups | Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'PRE_MIGRATION') } | Select-Object -First 1
        foreach ($old in @($backups | Select-Object -Skip $Keep)) {
            if (($lastMigration -and $old.FullName -eq $lastMigration.FullName) -or
                (Test-Path -LiteralPath (Join-Path $old.FullName 'RECOVERY_REQUIRED'))) {
                Log "  protected recovery snapshot: $($old.FullName)"
                continue
            }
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
    if ($WebOnly -and ($StageOnly -or $Hot -or $Rollback -or $Managed -or $Force)) {
        throw '-WebOnly cannot be combined with -StageOnly, -Hot, -Rollback, -Managed or -Force'
    }
    if ($StageOnly -and ($Force -or $Rollback -or $Managed -or $Hot)) { throw '-StageOnly cannot be combined with -Force or -Rollback, -Managed or -Hot' }
    if ($Hot -and ($Force -or $Rollback -or $Managed)) { throw '-Hot cannot be combined with -Force, -Rollback or -Managed' }
    $Hash = GitValue @('rev-parse','--verify',"$Commit^{commit}")
    $Commit = $Hash
    $state = $null
    if (Test-Path -LiteralPath $StatePath) { $state = Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json }
    if ($StagedRollback -and !$Rollback) { throw '-StagedRollback requires -Rollback' }
    if ($StagedRollback -and $DryRun) {
        $Target = ResolveKeeperRelease $Hash (Join-Path $ReleaseRoot $Hash.Substring(0,12)) $null
    } elseif ($Rollback -and $DryRun -and (!$state -or !$state.PSObject.Properties['keeper'] -or !$state.keeper)) {
        if (!$state -or !$state.previous) { throw "No previous release recorded for $HarnessHome port $Port" }
        # Mandatory commit is a safety guard: rollback must name the expected previous commit.
        if ($state.previous.commit -ne $Hash) { throw "Rollback target mismatch: previous commit is $($state.previous.commit)" }
        $Target = $state.previous
    }
    if ($DryRun) {
        if ($WebOnly) {
            Log "DRY RUN WEB ONLY: build committed frontend $Hash; require a serving managed brain on port $Port; no Rust build, restart, history or deploy-state write"
            exit 0
        }
        if ($StageOnly) {
            Log "DRY RUN STAGE: build/reuse ${Hash} in $ReleaseRoot only; no deploy or process action"
            exit 0
        }
        if ($Hot) {
            Log "DRY RUN HOT: stage $Hash; require a running managed keeper; poll its exact verdict; never cold-stop or fall back"
            exit 0
        }
        $plannedBackupRoot = ResolveBackupRoot $HarnessHome
        Log "DRY RUN: no directories, locks, builds, backups, history writes, process starts or stops"
        Log "Commit=$Hash; port=$Port; home=$HarnessHome; backup root=$plannedBackupRoot; release root=$ReleaseRoot"
        Log "Plan: build/reuse (target dir $TargetDir) -> bridge check -> wait for idle -> database-only online SQLite snapshot, only if the target has unapplied migrations (none: skipped; -SkipBackup: skipped) -> recheck idle -> verify/stop owner -> start hidden (--no-open) -> measure stop-to-health -> healthz/session.list/decision.get/cache.keepalive.get smoke -> commit state"
        Log "Failure after stop: restart the previous executable if the migration ledger matches or its read-only preflight accepts the database (no automatic data downgrade). Keep=$Keep; after success older deploy backups of this port are deleted, releases are kept."
        if ($Managed -or ($state -and $state.PSObject.Properties['keeper'] -and $state.keeper)) {
            Log 'Managed cold plan: verify current brain and keeper; stop the keeper tree; start managed unless rollback release is cold-only'
        }
        if ($Rollback) {
            if ($Target) { Log "Rollback target=$($Target.release)" }
            else { Log 'Rollback target and mandatory commit guard will use the running keeper status' }
        }
        $plannedExe=if ($Target) {$Target.exe} else {Join-Path (Join-Path $ReleaseRoot $Hash.Substring(0,12)) "harness.exe"}
        InstallCli ([pscustomobject]@{exe=$plannedExe})
        exit 0
    }
    New-Item -ItemType Directory -Path $HarnessHome,$ReleaseRoot,(Join-Path $HarnessHome 'logs') -Force | Out-Null
    if (!$StageOnly -and !$Hot -and !$WebOnly) { $BackupRoot = ResolveBackupRoot $HarnessHome -CreateIfMissing }
    # Serialize across ports in the same home and across homes sharing build/release storage.
    $Locks += LockFile (Join-Path $HarnessHome 'deploy.lock')
    $Locks += LockFile (Join-Path $ReleaseRoot '.deploy.lock')
    Register-HarnessHome $ReleaseRoot $HarnessHome
    # Re-read state only after locking (the pre-lock value is for dry-run planning only).
    $state = $null
    if (Test-Path -LiteralPath $StatePath) { $state = Get-Content -Raw -LiteralPath $StatePath | ConvertFrom-Json }
    if ($WebOnly) {
        Publish-WebOnly $Hash (InspectCurrent $state)
        exit 0
    }
    if (!$Rollback) {
        $Target = [pscustomobject]@{release=(Join-Path $ReleaseRoot $Hash.Substring(0,12))}
        $Target = BuildRelease $Hash
    }
    if ($StageOnly) { Log "Staged $($Target.commit) at $($Target.release); listener unchanged"; exit 0 }
    $owner = InspectCurrent $state
    $managedOwner = RunningKeeper $owner
    if ($Hot) { InvokeHotDeploy $Target $owner $state }
    $CliStartLease = AcquireCliStartLease (Join-Path $HarnessHome "cli-start-$Port.lock")
    if ($Rollback) {
        if (!$managedOwner -and $state -and $state.PSObject.Properties['keeper'] -and $state.keeper) {
            throw 'Managed keeper is unavailable; cannot verify its previous release. Use an explicit cold target.'
        }
        $rollbackTarget = if ($PSBoundParameters['StagedRollback']) {
            ResolveKeeperRelease $Hash (Join-Path $ReleaseRoot $Hash.Substring(0,12)) $null
        } elseif ($managedOwner) {$owner.previous} elseif ($state) {$state.previous} else {$null}
        if (!$rollbackTarget) { throw "No previous release recorded for $HarnessHome port $Port" }
        if ($rollbackTarget.commit -ne $Hash) { throw "Rollback target mismatch: previous commit is $($rollbackTarget.commit)" }
        $Target = $rollbackTarget
        AssertReleaseBuild $Hash $Target.working_dir
        CheckBridge $Target.working_dir
        CheckRollbackTarget $Target
    }
    $wasManaged = [bool]($managedOwner -or (!$owner -and $state -and $state.PSObject.Properties['keeper'] -and $state.keeper))
    $asManaged = [bool]($Managed -or $wasManaged)
    if ($asManaged -and !(HasKeeperProtocol $Target)) {
        if (!$Rollback -and ($managedOwner -or $Managed)) { throw 'Managed deployment requires a staged release with a keeper protocol' }
        Log 'Recovery target is cold-only; starting ordinary serve'
        $asManaged = $false
    }
    $slots = PlanColdSlots $owner $state $Target $wasManaged $asManaged -ExplicitManaged:$Managed
    $Previous = $slots.restart
    $NextPrevious = $slots.previous
    $RecoveryPrevious = $slots.recoveryPrevious
    if ($Previous) {
        if (!(Test-Path -LiteralPath $Previous.exe)) { throw 'Previous executable missing: cannot guarantee rollback' }
        AssertReleaseBuild $Previous.commit $Previous.working_dir
        CheckBridge $Previous.working_dir
    }
    if ($owner -and $Force) { Log "WARNING: -Force skips busy checks; active work may be interrupted" }
    Wait-DeployIdle $owner $IdleWaitSeconds
    # ---- pre-stop backup ----
    $BackupNeeded = PlanPreStopBackup $Target
    if ($BackupNeeded) {
    AssertBackupDiskSpace $HarnessHome $BackupRoot
    $Backup = Join-Path $BackupRoot "backup-pre-$Stamp-$($Hash.Substring(0,12))-$RunId"
    Log "Pre-stop backup: $Backup/pre-stop/data/database.sqlite (online SQLite snapshot, database only)"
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
    $SmokeTimeoutSeconds = PrepareRecoveryPoint $Backup $SmokeTimeoutSeconds ($PSBoundParameters.ContainsKey('SmokeTimeoutSeconds'))
    }
    # A new run may have started during the backup; do not enter rollback on refusal.
    if ($BackupNeeded) { Wait-DeployIdle $owner 0 }
    if ($managedOwner) {
        $currentOwner = InspectCurrent $state
        if (!$currentOwner -or $currentOwner.id -ne $owner.id -or $currentOwner.brain_id -ne $owner.brain_id -or
            $currentOwner.brain_ticks -ne $owner.brain_ticks -or $currentOwner.descriptor.commit -ne $owner.descriptor.commit) {
            throw 'Keeper ownership or serving release changed during backup; deployment postponed'
        }
    }
    # Set before stopping: even a stop timeout/failure attempts recovery, but never kills an unknown owner.
    $Stopped = $true
    $switchTimer = [Diagnostics.Stopwatch]::StartNew()
    StopOwned $owner
    $Started = StartRelease $Target -AsManaged:$asManaged
    $NewProcess = $Started   # On failed readiness clean up this launcher's tree.
    $NewProcess = WaitReleaseHealth $Started $Target
    $switchTimer.Stop()
    if ($owner) {
        $StopToHealthMs = $switchTimer.ElapsedMilliseconds
        Log "Stop-to-health: ${StopToHealthMs} ms (smoke follows)"
    } else { Log "Start-to-health (no previous listener): $($switchTimer.ElapsedMilliseconds) ms" }
    Smoke $NewProcess $Target
    InstallCli $Target
    SaveDeployment $Target $NextPrevious $NewProcess
    WriteHistory $(if ($Rollback) {'rollback-ok'} else {'deploy-ok'})
    try { CompleteRecoveryPoint $Backup; PruneDeploymentCopies; Retention } catch { Log "Retention failed (service is healthy): $_" }
} catch {
    $reason = $_.Exception.Message
    Log "FAILED: $reason"
    if (!$DryRun -and !$WebOnly -and (Test-Path -LiteralPath $HarnessHome)) {
        try { WriteHistory 'failed' $reason } catch { Log "WriteHistory write failed: $_" }
    }
    if ($Stopped) {
        try {
            if ($NewProcess) { StopOwned $NewProcess }
            if ($Previous) {
                AssertAutoRollbackSchema $Backup
                Log "Automatic rollback: $($Previous.release); reason: $reason"
                $restoreManaged = [bool]($wasManaged -and (HasKeeperProtocol $Previous))
                $restored = StartRelease $Previous -AsManaged:$restoreManaged
                try {
                    $restored = WaitReleaseHealth $restored $Previous
                    $RequireClaudeReady = $false # Fallback can predate the strict smoke contract.
                    Smoke $restored $Previous
                } catch {
                    StopOwned $restored
                    throw
                }
                InstallCli $Previous
                # Preserve the old previous slot; failed target never becomes a valid rollback target.
                SaveDeployment $Previous $RecoveryPrevious $restored
                WriteHistory 'auto-rollback-ok' $reason
                try { CompleteRecoveryPoint $Backup; PruneDeploymentCopies } catch { Log "Retention failed (rollback is healthy): $_" }
            } else { WriteHistory 'no-previous-release' 'First deployment failed; no prior executable to restart' }
        } catch {
            Log "AUTOMATIC ROLLBACK FAILED: $_"
            if (!$Backup -and $Previous) {
                Log "No pre-deployment database backup exists for this run (no pending migration, or -SkipBackup). The database schema was not changed by a pending migration unless -SkipBackup hid one; investigate the failure and restart the previous release $($Previous.release) against the current data. Older backups under the backup root are NOT a substitute for later writes."
            }
            if ($Backup -and $Previous) {
                Log "If the previous release cannot open the migrated DB, restore the database from the pre-deployment backup (docs/deploy-recovery.md):"
                Log "1. Stop the keeper and every writer. Preserve the complete current $HarnessHome/data including database.sqlite-wal and -shm."
                Log "2. In a separate copy of the home, restore $Backup/pre-stop/data/database.sqlite to data/database.sqlite without stale WAL/SHM. Verify integrity and reconcile writes since the snapshot."
                Log "3. After verifying the copy and approving recovery, move the original data aside, install the verified data and restart the previous release $($Previous.release). Do not overwrite later writes."
            }
            try { WriteHistory 'auto-rollback-failed' "$reason; recovery: $_" } catch { Log "WriteHistory write failed: $_" }
        }
    }
    exit 1
} finally {
    if (!$Stopped -and $Backup) {
        # Refused after snapshot but before any stop: no migration was possible.
        try { [IO.File]::Delete((Join-Path $Backup 'RECOVERY_REQUIRED')) } catch { Log "Snapshot remains protected: $_" }
    }
    ReleaseCliStartLease $CliStartLease
    foreach ($handle in $Locks) { $handle.Dispose() }
}
