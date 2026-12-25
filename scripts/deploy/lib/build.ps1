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
            Install-CachedNodeModules 'bridge-claude' (Join-Path $dir 'bridge/claude')
            Build-WebDist $Hash (Join-Path $dir 'web')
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
