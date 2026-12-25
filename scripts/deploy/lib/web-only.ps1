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
        $webDir = Join-Path $scratch 'web'
        $dist = Join-Path $webDir 'dist'
        try {
            Log "Building frontend $Hash only; the serving brain stays up"
            Build-WebDist $Hash $webDir
            $null = Assert-WebOnlyBuild $dist $Hash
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
