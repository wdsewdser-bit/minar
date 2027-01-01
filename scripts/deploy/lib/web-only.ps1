# The managed brain exposes an instance id, not an arbitrary filesystem path.
function Get-WebOnlyHealth($Owner) {
    $brain = Get-Process -Id $Owner.brain_id -ErrorAction Stop
    $health = Wait-HarnessHealth ([pscustomobject]@{process=$brain; stderr='the managed keeper log'}) $Port 10 (Get-HarnessBuildId $Owner.descriptor)
    if (!$health.PSObject.Properties['frontend_overlay_id'] -or $health.frontend_overlay_id -cnotmatch '^[0-9a-f]{32}$') {
        throw 'Running brain does not support -WebOnly; fully deploy a release with WebOnly support first'
    }
    return $health
}
# Returns the commit compiled into the page, which is another one when web/ did not change since that
# build. Never rewrite the marker: /healthz reports it and the page warns if its own commit differs.
function Assert-WebOnlyBuild([string]$Dist, [string]$Hash, [switch]$Alternate) {
    if (!(Test-Path -LiteralPath (Join-Path $Dist 'index.html') -PathType Leaf)) { throw 'Web build is missing index.html' }
    $marker = Get-Content -Raw -LiteralPath (Join-Path $Dist 'build-info.json') | ConvertFrom-Json
    $built = [string]$marker.web_commit
    $isAlternate = $null -ne $marker.PSObject.Properties['ui_stack'] -and $marker.ui_stack -ceq 'solid-kobalte-tailwind4'
    if ([bool]$Alternate -ne $isAlternate) { throw "Web build flavor mismatch for $Dist" }
    if ($Alternate -and $built -cne $Hash) { throw "Alternate build mismatch: expected $Hash, got $built" }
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
# Overlay pointers must be 40 hex characters. Separate the two variants of the
# same git commit without falsifying the embedded source marker.
function Get-WebOnlyBuildKey([string]$Hash, [switch]$Alternate) {
    if (!$Alternate) { return $Hash }
    $sha = [Security.Cryptography.SHA1]::Create()
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes("minar-web-alt-v1:$Hash")
        return [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-','').ToLowerInvariant()
    } finally { $sha.Dispose() }
}
function Build-AlternateWebDist([string]$Hash, [string]$WebDir) {
    if (!(Test-Path -LiteralPath (Join-Path $WebDir 'pnpm-lock.yaml') -PathType Leaf)) {
        throw 'The requested commit does not have the alternate UI source and lockfile'
    }
    Push-Location -LiteralPath $WebDir
    try {
        # No global install and no dependency lifecycle scripts.
        Native 'npm.cmd' @('exec','--yes','--package=pnpm@10.26.1','--','pnpm','install','--frozen-lockfile','--ignore-scripts')
        Native 'npm.cmd' @('run','build')
    } finally { Pop-Location }
}
function Publish-WebOnly([string]$Hash, $Owner, [switch]$Alternate) {
    if (!(RunningKeeper $Owner) -or !$Owner.brain_id) {
        throw '-WebOnly requires a serving managed brain; nothing was restarted'
    }
    $before = Get-WebOnlyHealth $Owner
    $root = Join-Path (Join-Path (Join-Path $HarnessHome 'web-only') "$Port") $before.frontend_overlay_id
    $builds = Join-Path $root 'builds'
    $buildKey = Get-WebOnlyBuildKey $Hash -Alternate:$Alternate
    $published = Join-Path $builds $buildKey
    if (!(Test-Path -LiteralPath $published)) {
        [IO.Directory]::CreateDirectory($builds) | Out-Null
        $scratch = Join-Path $root "build-$RunId"
        Native 'git' @('-C',$Repo,'worktree','add','--detach',$scratch,$Hash)
        $webDir = Join-Path $scratch $(if ($Alternate) { 'web-alt' } else { 'web' })
        $dist = Join-Path $webDir 'dist'
        try {
            Log "Building frontend $Hash only; the serving brain stays up"
            if ($Alternate) { Build-AlternateWebDist $Hash $webDir } else { Build-WebDist $Hash $webDir }
            $null = Assert-WebOnlyBuild $dist $Hash -Alternate:$Alternate
            Add-WebOnlyAssets $dist $root
            [IO.Directory]::Move($dist, $published)
        } finally {
            try {
                Remove-JunctionSafe (Join-Path $webDir 'node_modules') # git would follow the link and empty the cache
                & git -C $Repo worktree remove --force $scratch | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "git exit $LASTEXITCODE" }
            } catch { Log "Could not remove the temporary worktree ${scratch}: $_" }
        }
    }
    $built = Assert-WebOnlyBuild $published $Hash -Alternate:$Alternate
    $current = Get-WebOnlyHealth $Owner
    if ($current.frontend_overlay_id -cne $before.frontend_overlay_id) { throw 'Serving brain changed during build; frontend was not switched' }
    $pointer = Join-Path $root 'current'
    $previousKey = if (Test-Path -LiteralPath $pointer -PathType Leaf) {
        (Get-Content -Raw -LiteralPath $pointer).Trim()
    } else { $null }
    Set-WebOnlyPointer $root $buildKey
    try {
        $after = Get-WebOnlyHealth $Owner
        if ($after.frontend_overlay_id -cne $before.frontend_overlay_id -or
            !$after.PSObject.Properties['frontend_commit'] -or $after.frontend_commit -cne $built) {
            throw 'Could not verify the new frontend on the original brain'
        }
        # Commit alone cannot distinguish two flavors of the same commit.
        $serving = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/build-info.json" -Headers @{'Cache-Control'='no-cache'} -TimeoutSec 10
        $servingAlternate = $null -ne $serving.PSObject.Properties['ui_stack'] -and $serving.ui_stack -ceq 'solid-kobalte-tailwind4'
        if ($serving.web_commit -cne $built -or [bool]$Alternate -ne $servingAlternate) {
            throw 'Served build marker does not match the requested source commit and UI flavor'
        }
    } catch {
        # Restore the prior valid pointer, or remove only this pointer to select
        # the immutable stock bundle. The brain and active work are untouched.
        if ($previousKey -cmatch '^[0-9a-f]{40}$' -and (Test-Path -LiteralPath (Join-Path (Join-Path $builds $previousKey) 'index.html'))) {
            Set-WebOnlyPointer $root $previousKey
        } else {
            Remove-Item -LiteralPath $pointer -Force -ErrorAction SilentlyContinue
        }
        throw
    }
    if ($built -cne $Hash) { Log "web/ is the same in $Hash and in $built, which the page reports as its version" }
    $flavor = if ($Alternate) { 'alternate' } else { 'stock' }
    Log "Frontend now $Hash ($flavor) at http://127.0.0.1:$Port (brain PID $($Owner.brain_id) unchanged)"
    [pscustomobject]@{frontend_commit=$built; frontend_flavor=$flavor; backend_commit=$after.backend_commit; brain_pid=$Owner.brain_id}
}
