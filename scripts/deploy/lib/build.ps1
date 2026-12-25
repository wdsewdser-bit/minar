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
