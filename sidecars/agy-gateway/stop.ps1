$ErrorActionPreference = 'Stop'
$state = if ($env:AGY_GW_STATE) { [IO.Path]::GetFullPath($env:AGY_GW_STATE) } else { Join-Path $PSScriptRoot '.runtime' }
$control = Join-Path $state 'control.json'
if (!(Test-Path -LiteralPath $control)) { Write-Output 'AGY Gateway is not running in this state directory'; exit 0 }
$ctl = Get-Content -LiteralPath $control -Raw | ConvertFrom-Json
if ($ctl.port -in 8766,18766,18767,8787,8788 -or $ctl.port -lt 1024 -or $ctl.port -gt 65535 -or $ctl.token -notmatch '^[a-f0-9]{36}$') { throw 'Invalid control file' }
$p = Get-Process -Id $ctl.pid -ErrorAction SilentlyContinue
if (!$p) { throw 'Stale control file; no process was stopped.' }
try { Invoke-RestMethod -Uri "http://127.0.0.1:$($ctl.port)/_shutdown" -Method Post -Headers @{ Authorization = 'Bearer ' + $ctl.token } -TimeoutSec 3 | Out-Null }
catch { if (!$p.HasExited -and (Test-Path -LiteralPath $control)) { throw } }
if (!$p.WaitForExit(10000)) { throw 'Gateway did not exit; no other process was touched.' }
Write-Output "AGY Gateway stopped pid=$($ctl.pid)"
