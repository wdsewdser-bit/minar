# The managed brain exposes an instance id, not an arbitrary filesystem path.
function Get-WebOnlyHealth($Owner) {
    $brain = Get-Process -Id $Owner.brain_id -ErrorAction Stop
    $health = Wait-HarnessHealth ([pscustomobject]@{process=$brain; stderr='the managed keeper log'}) $Port 10 (Get-HarnessBuildId $Owner.descriptor)
    if (!$health.PSObject.Properties['frontend_overlay_id'] -or $health.frontend_overlay_id -cnotmatch '^[0-9a-f]{32}$') {
        throw 'Running brain does not support -WebOnly; fully deploy a release with WebOnly support first'
    }
    return $health
}
# Commits with the same tree for web/ have the same frontend. $null for an unknown commit.
function Get-WebTreeHash([string]$Commit) {
    if ($Commit -cnotmatch '^[0-9a-f]{40}$') { return $null }
    $oldEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $tree = & git -C $Repo rev-parse --verify --quiet "${Commit}:web" 2>$null
        if ($LASTEXITCODE -ne 0) { return $null }
    } finally {
        $ErrorActionPreference = $oldEap
    }
    $tree = "$($tree | Select-Object -Last 1)".Trim()
    if ($tree -cmatch '^[0-9a-f]{40}$') { return $tree }
    return $null
}
# Returns the commit compiled into the page, which is another one when web/ did not change since that
# build. Never rewrite the marker: /healthz reports it and the page warns if its own commit differs.
function Assert-WebOnlyBuild([string]$Dist, [string]$Hash) {
    if (!(Test-Path -LiteralPath (Join-Path $Dist 'index.html') -PathType Leaf)) { throw 'Web build is missing index.html' }
    $built = [string](Get-Content -Raw -LiteralPath (Join-Path $Dist 'build-info.json') | ConvertFrom-Json).web_commit
    if ($built -cne $Hash) {
        $tree = Get-WebTreeHash $Hash
        if (!$tree -or $tree -cne (Get-WebTreeHash $built)) { throw "Web build mismatch: expected $Hash, got $built" }
    }
    return $built
}
function Add-WebOnlyAssets([string]$Dist, [string]$Root) {
    $source = Join-Path $Dist 'assets'
    if (!(Test-Path -LiteralPath $source)) { return }
    foreach ($file in Get-ChildItem -LiteralPath $source -File -Recurse) {
        # Vite output under assets/ is content-addressed. Publish each file by
        # same-volume rename before any index referencing it becomes current.
        $destination = Join-Path (Join-Path $Root 'assets') $file.FullName.Substring($source.Length + 1)
        if (!(Test-Path -LiteralPath $destination)) {
            [IO.Directory]::CreateDirectory((Split-Path -Parent $destination)) | Out-Null
            [IO.File]::Move($file.FullName, $destination)
        }
    }
    [IO.Directory]::Delete($source, $true)
}
function Set-WebOnlyPointer([string]$Root, [string]$Hash) {
    $pointer = Join-Path $Root 'current'
    $temp = "$pointer.$RunId.tmp"
    $backup = "$pointer.$RunId.tmp.old"
    try {
        [IO.File]::WriteAllText($temp, $Hash, $Utf8)
        if (Test-Path -LiteralPath $pointer) {
            [IO.File]::Replace($temp, $pointer, $backup)
        } else {
            [IO.File]::Move($temp, $pointer)
        }
    } finally {
        Remove-Item -LiteralPath $temp,$backup -Force -ErrorAction SilentlyContinue
    }
}
function Get-WebOnlyDepsCacheRoot {
    $configured = Get-Variable -Name ReleaseRoot -ValueOnly -ErrorAction SilentlyContinue
    $base = if ($configured) { [IO.Path]::GetFullPath($configured) } else { Join-Path $HarnessHome 'releases' }
    return (Join-Path $base '.deps-cache')
}
function Remove-JunctionSafe([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path -Force
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        [IO.Directory]::Delete($Path, $false)
    } else {
        [IO.Directory]::Delete($Path, $true)
    }
}
function Install-WebOnlyCachedModules([string]$WebDir) {
    $lockFile = Join-Path $WebDir 'package-lock.json'
    if (!(Test-Path -LiteralPath $lockFile -PathType Leaf)) {
        Native 'npm.cmd' @('--prefix',$WebDir,'ci','--no-audit','--no-fund')
        return $null
    }
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $fullSha = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($lockFile))).Replace('-','').ToLowerInvariant()
    } finally { $sha.Dispose() }
    $sha16 = $fullSha.Substring(0,16)
    $cacheRoot = Get-WebOnlyDepsCacheRoot
    $null = [IO.Directory]::CreateDirectory($cacheRoot)
    $entryDir = Join-Path $cacheRoot "web-$sha16"
    $cachedModules = Join-Path $entryDir 'node_modules'
    $readyMarker = Join-Path $entryDir '.ready'
    $lockPath = Join-Path $cacheRoot ".lock-web-$sha16"
    $entryLock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    try {
        if ((Test-Path -LiteralPath $readyMarker -PathType Leaf) -and (Test-Path -LiteralPath $cachedModules -PathType Container)) {
            Log "Reuse cached web node_modules ($sha16)"
        } else {
            Log "Populate web node_modules cache ($sha16)"
            if (Test-Path -LiteralPath $entryDir) { [IO.Directory]::Delete($entryDir, $true) }
            $stage = Join-Path $cacheRoot ".tmp-web-$sha16-$RunId-$([Guid]::NewGuid().ToString('N').Substring(0,6))"
            try {
                $null = [IO.Directory]::CreateDirectory($stage)
                foreach ($f in @('package.json','package-lock.json','.npmrc')) {
                    $srcFile = Join-Path $WebDir $f
                    if (Test-Path -LiteralPath $srcFile -PathType Leaf) {
                        Copy-Item -LiteralPath $srcFile -Destination (Join-Path $stage $f) -Force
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
    $targetModules = Join-Path $WebDir 'node_modules'
    Remove-JunctionSafe $targetModules
    $cmdLine = 'mklink /J "' + $targetModules + '" "' + $cachedModules + '"'
    & cmd.exe /d /c $cmdLine | Out-Host
    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $targetModules)) {
        Log "WARNING: NTFS junction failed for $targetModules -> $cachedModules; falling back to directory copy"
        Copy-Item -LiteralPath $cachedModules -Destination $targetModules -Recurse -Force
    }
    return $targetModules
}
function Publish-WebOnly([string]$Hash, $Owner) {
    if (!(RunningKeeper $Owner) -or !$Owner.brain_id) {
        throw '-WebOnly requires a serving managed brain; nothing was restarted'
    }
    $before = Get-WebOnlyHealth $Owner
    $root = Join-Path (Join-Path (Join-Path $HarnessHome 'web-only') "$Port") $before.frontend_overlay_id
    $builds = Join-Path $root 'builds'
    $published = Join-Path $builds $Hash
    if (!(Test-Path -LiteralPath $published)) {
        [IO.Directory]::CreateDirectory($builds) | Out-Null
        $scratch = Join-Path $root "build-$RunId"
        Native 'git' @('-C',$Repo,'worktree','add','--detach',$scratch,$Hash)
        $linkedModules = $null
        try {
            Log "Building frontend $Hash only; the serving brain stays up"
            $webDir = Join-Path $scratch 'web'
            $dist = Join-Path $scratch 'web/dist'
            $reusedDist = $false
            $webTreeHash = $null
            if (Test-Path -LiteralPath (Join-Path $webDir 'package-lock.json') -PathType Leaf) { $webTreeHash = Get-WebTreeHash $Hash }
            if ($webTreeHash) {
                $cacheRoot = Get-WebOnlyDepsCacheRoot
                $entryDir = Join-Path $cacheRoot ("web-dist-" + $webTreeHash.Substring(0,16))
                $cachedDist = Join-Path $entryDir 'dist'
                $readyMarker = Join-Path $entryDir '.ready'
                $markerFile = Join-Path $cachedDist 'build-info.json'
                if ((Test-Path -LiteralPath $readyMarker -PathType Leaf) -and (Test-Path -LiteralPath $markerFile -PathType Leaf)) {
                    $cachedInfo = Get-Content -Raw -LiteralPath $markerFile | ConvertFrom-Json
                    if ($webTreeHash -ceq (Get-WebTreeHash $cachedInfo.web_commit)) {
                        Copy-Item -LiteralPath $cachedDist -Destination $dist -Recurse -Force
                        Log "Reuse cached web/dist for $Hash (web tree $($webTreeHash.Substring(0,16)))"
                        $reusedDist = $true
                    }
                }
            }
            if (!$reusedDist) {
                $linkedModules = Install-WebOnlyCachedModules $webDir
                Native 'npm.cmd' @('--prefix',$webDir,'run','build')
            }
            $null = Assert-WebOnlyBuild $dist $Hash
            if ($webTreeHash -and !$reusedDist) {
                $cacheRoot = Get-WebOnlyDepsCacheRoot
                $null = [IO.Directory]::CreateDirectory($cacheRoot)
                $sha16 = $webTreeHash.Substring(0,16)
                $entryDir = Join-Path $cacheRoot "web-dist-$sha16"
                $readyMarker = Join-Path $entryDir '.ready'
                $distLock = [IO.File]::Open((Join-Path $cacheRoot ".lock-web-dist-$sha16"), 'OpenOrCreate', 'ReadWrite', 'None')
                try {
                    if (!(Test-Path -LiteralPath $readyMarker -PathType Leaf)) {
                        if (Test-Path -LiteralPath $entryDir) { [IO.Directory]::Delete($entryDir, $true) }
                        $stageDist = Join-Path $cacheRoot ".tmp-web-dist-$sha16-$RunId-$([Guid]::NewGuid().ToString('N').Substring(0,6))"
                        try {
                            $null = [IO.Directory]::CreateDirectory($stageDist)
                            Copy-Item -LiteralPath $dist -Destination (Join-Path $stageDist 'dist') -Recurse -Force
                            [IO.Directory]::Move($stageDist, $entryDir)
                            [IO.File]::WriteAllText($readyMarker, $webTreeHash, $Utf8)
                        } finally {
                            if (Test-Path -LiteralPath $stageDist) { try { [IO.Directory]::Delete($stageDist, $true) } catch {} }
                        }
                    }
                } finally { $distLock.Dispose() }
            }
            Add-WebOnlyAssets $dist $root
            [IO.Directory]::Move($dist, $published)
        } finally {
            if ($linkedModules) {
                try { Remove-JunctionSafe $linkedModules } catch { Log "Could not remove node_modules link $linkedModules`: $_" }
            }
            & git -C $Repo worktree remove --force $scratch | Out-Host
            if ($LASTEXITCODE -ne 0) { Log "Could not remove temporary worktree: $scratch" }
        }
    }
    $built = Assert-WebOnlyBuild $published $Hash
    $current = Get-WebOnlyHealth $Owner
    if ($current.frontend_overlay_id -cne $before.frontend_overlay_id) { throw 'Serving brain changed during build; frontend was not switched' }
    Set-WebOnlyPointer $root $Hash
    $after = Get-WebOnlyHealth $Owner
    if ($after.frontend_overlay_id -cne $before.frontend_overlay_id -or
        !$after.PSObject.Properties['frontend_commit'] -or $after.frontend_commit -cne $built) {
        throw 'Could not verify the new frontend on the original brain'
    }
    if ($built -cne $Hash) { Log "web/ is the same in $Hash and in $built, which the page reports as its version" }
    Log "Frontend now $Hash at http://127.0.0.1:$Port (brain PID $($Owner.brain_id) unchanged)"
    [pscustomobject]@{frontend_commit=$built; backend_commit=$after.backend_commit; brain_pid=$Owner.brain_id}
}
