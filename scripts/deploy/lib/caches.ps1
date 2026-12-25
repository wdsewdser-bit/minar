# What releases share instead of installing or building it again: <release root>/.deps-cache/<name>-<key>. An entry is
# complete when it contains ".ready". disk-check.ps1 deletes the entries that nothing uses. Whoever calls these functions
# holds the deployment lock of the release root. They read $Repo, $ReleaseRoot and $Utf8.
function Get-CacheEntryPath([string]$Name, [string]$Key) {
    return [IO.Path]::GetFullPath((Join-Path $ReleaseRoot ".deps-cache/$Name-$($Key.Substring(0,16))"))
}
# Replaces an entry by what $Fill puts into the empty folder it is called with.
function Set-CacheEntry([string]$Entry, [string]$Key, [scriptblock]$Fill) {
    $stage = Join-Path (Split-Path -Parent $Entry) ".tmp-$([Guid]::NewGuid().ToString('N'))"
    try {
        $null = [IO.Directory]::CreateDirectory($stage)
        & $Fill $stage | Out-Host
        if (Test-Path -LiteralPath $Entry) { [IO.Directory]::Delete($Entry, $true) }
        [IO.Directory]::Move($stage, $Entry)
        [IO.File]::WriteAllText((Join-Path $Entry '.ready'), $Key, $Utf8)
    } finally {
        if (Test-Path -LiteralPath $stage) { try { [IO.Directory]::Delete($stage, $true) } catch {} }
    }
}
# Links <Directory>/node_modules to the packages that its package-lock.json names. Leaves installed packages alone.
function Install-CachedNodeModules([string]$Name, [string]$Directory) {
    $modules = Join-Path $Directory 'node_modules'
    if (Test-Path -LiteralPath $modules -PathType Container) { return }
    # Not with Get-FileHash: a Windows PowerShell that was started by a program of PowerShell 7 does not find it.
    $content = [IO.File]::ReadAllBytes((Join-Path $Directory 'package-lock.json'))
    $key = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($content)).Replace('-','').ToLowerInvariant()
    $entry = Get-CacheEntryPath $Name $key
    $cached = Join-Path $entry 'node_modules'
    if ((Test-Path -LiteralPath (Join-Path $entry '.ready') -PathType Leaf) -and (Test-Path -LiteralPath $cached -PathType Container)) {
        Log "Reuse the cached packages $entry"
    } else {
        Log "Install the packages $entry"
        Set-CacheEntry $entry $key {
            param($stage)
            foreach ($file in @('package.json','package-lock.json','.npmrc')) {
                $source = Join-Path $Directory $file
                if (Test-Path -LiteralPath $source -PathType Leaf) { [IO.File]::Copy($source, (Join-Path $stage $file)) }
            }
            Native 'npm.cmd' @('--prefix',$stage,'ci','--no-audit','--no-fund')
            if (!(Test-Path -LiteralPath (Join-Path $stage 'node_modules') -PathType Container)) { throw "npm ci did not produce node_modules in $stage" }
        }
    }
    Link-DirOrCopy $modules $cached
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
# Whether the pages in $Dist were built from this tree of web/.
function Test-WebDist([string]$Dist, [string]$Tree) {
    $marker = Join-Path $Dist 'build-info.json'
    foreach ($file in @((Join-Path $Dist 'index.html'), $marker)) {
        if (!(Test-Path -LiteralPath $file -PathType Leaf)) { return $false }
    }
    return $Tree -ceq (Get-WebTreeHash (Get-Content -Raw -LiteralPath $marker | ConvertFrom-Json).web_commit)
}
# Puts the pages of a commit into <WebDir>/dist. Without a change of web/ these are the cached pages of another commit:
# the scripts contain that commit, and build-info.json names it.
function Build-WebDist([string]$Hash, [string]$WebDir) {
    $dist = Join-Path $WebDir 'dist'
    $tree = Get-WebTreeHash $Hash
    if ($tree) {
        $entry = Get-CacheEntryPath 'web-dist' $tree
        if ((Test-Path -LiteralPath (Join-Path $entry '.ready') -PathType Leaf) -and (Test-WebDist (Join-Path $entry 'dist') $tree)) {
            Log "Reuse the cached pages $entry"
            Copy-Item -LiteralPath (Join-Path $entry 'dist') -Destination $dist -Recurse
            return
        }
    }
    Install-CachedNodeModules 'web' $WebDir
    Native 'npm.cmd' @('--prefix',$WebDir,'run','build')
    if ($tree -and (Test-WebDist $dist $tree)) {
        Set-CacheEntry $entry $tree { param($stage) Copy-Item -LiteralPath $dist -Destination (Join-Path $stage 'dist') -Recurse }
    }
}
