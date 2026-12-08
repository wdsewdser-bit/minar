# Offline: exercise the real publisher's file operations with fake build and health.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'deploy-web-only.ps1')
$HarnessHome = Join-Path ([IO.Path]::GetTempPath()) "minar-web-only-$([Guid]::NewGuid())"
$Repo = $PSScriptRoot
$Port = 8787
$RunId = 'fixture'
$Utf8 = New-Object Text.UTF8Encoding($false)
$script:fixtureSource = $null
$script:fixtureHash = $null
$script:fixtureBadMarker = $false
$script:fixtureReplaceBrain = $false
$script:fixtureHealthCalls = 0
$instance = 'c' * 32
$root = Join-Path (Join-Path (Join-Path $HarnessHome 'web-only') "$Port") $instance
$pointer = Join-Path $root 'current'

function Assert-Equal($Actual, $Expected) { if ($Actual -cne $Expected) { throw "Expected '$Expected', got '$Actual'" } }
function Log([string]$Message) {}
function RunningKeeper($Owner) { return $true }
function Get-WebOnlyHealth($Owner) {
    $script:fixtureHealthCalls += 1
    $live = if ($script:fixtureReplaceBrain -and $script:fixtureHealthCalls -ge 2) { 'd' * 32 } else { $instance }
    $frontend = if (Test-Path -LiteralPath $pointer) { [IO.File]::ReadAllText($pointer) } else { $Owner.descriptor.commit }
    return [pscustomobject]@{backend_commit=$Owner.descriptor.commit; frontend_commit=$frontend; frontend_overlay_id=$live}
}
function Native([string]$Program, [string[]]$Arguments) {
    if ($Program -ceq 'git') {
        Assert-Equal $Arguments[3] 'add'
        Assert-Equal $Arguments[4] '--detach'
        $script:fixtureSource = $Arguments[5]
        $script:fixtureHash = $Arguments[6]
        return
    }
    Assert-Equal $Program 'npm.cmd'
    if ($Arguments[2] -ceq 'ci') { return }
    Assert-Equal $Arguments[2] 'run'
    Assert-Equal $Arguments[3] 'build'
    $dist = Join-Path $script:fixtureSource 'web/dist'
    $assets = Join-Path $dist 'assets'
    [IO.Directory]::CreateDirectory($assets) | Out-Null
    [IO.File]::WriteAllText((Join-Path $dist 'index.html'), $script:fixtureHash, $Utf8)
    [IO.File]::WriteAllText((Join-Path $assets "main-$script:fixtureHash.js"), 'fixture', $Utf8)
    $mark = $script:fixtureHash
    if ($script:fixtureBadMarker) { $mark += '-dirty' }
    [IO.File]::WriteAllText((Join-Path $dist 'build-info.json'), "{`"web_commit`":`"$mark`"}", $Utf8)
}
function git {
    Assert-Equal $args[3] 'remove'
    Assert-Equal $args[4] '--force'
    Remove-Item -LiteralPath $args[5] -Recurse -Force
    $global:LASTEXITCODE = 0
}
function Assert-PublishFails([string]$Hash, [string]$Text) {
    try { $null = Publish-WebOnly $Hash $owner }
    catch {
        if (!$_.Exception.Message.Contains($Text)) { throw }
        return
    }
    throw 'Publish unexpectedly succeeded'
}

try {
    $owner = [pscustomobject]@{brain_id=701; descriptor=[pscustomobject]@{commit=('a' * 40)}}
    $first = 'b' * 40
    $second = 'c' * 40
    Assert-Equal (Publish-WebOnly $first $owner).brain_pid 701
    Assert-Equal ([IO.File]::ReadAllText($pointer)) $first
    Assert-Equal (Publish-WebOnly $second $owner).backend_commit $owner.descriptor.commit
    Assert-Equal ([IO.File]::ReadAllText($pointer)) $second
    Assert-Equal (Test-Path -LiteralPath (Join-Path (Join-Path $root 'assets') "main-$first.js")) $true
    Assert-Equal (Test-Path -LiteralPath "$pointer.$RunId.tmp.old") $false

    $script:fixtureBadMarker = $true
    Assert-PublishFails ('d' * 40) 'Web build mismatch'
    Assert-Equal ([IO.File]::ReadAllText($pointer)) $second
    $script:fixtureBadMarker = $false

    $script:fixtureHealthCalls = 0
    $script:fixtureReplaceBrain = $true
    Assert-PublishFails ('e' * 40) 'Serving brain changed'
    Assert-Equal ([IO.File]::ReadAllText($pointer)) $second
    Write-Host 'WebOnly: first install, atomic replacement, old assets, wrong build and replaced brain passed'
} finally {
    Remove-Item -LiteralPath $HarnessHome -Recurse -Force -ErrorAction SilentlyContinue
}
