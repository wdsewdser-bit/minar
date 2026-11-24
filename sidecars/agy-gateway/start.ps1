$ErrorActionPreference = 'Stop'
$state = if ($env:AGY_GW_STATE) { [IO.Path]::GetFullPath($env:AGY_GW_STATE) } else { Join-Path $PSScriptRoot '.runtime' }
New-Item -ItemType Directory -Force $state | Out-Null
if (Test-Path (Join-Path $state 'control.json')) { throw 'Existing control.json; use stop.ps1 or verify that the previous instance has exited before recovering the state directory.' }
$cert = if ($env:AGY_GW_TLS_CERT) { $env:AGY_GW_TLS_CERT } else { Join-Path $state 'tls\leaf.crt' }
$key = if ($env:AGY_GW_TLS_KEY) { $env:AGY_GW_TLS_KEY } else { Join-Path $state 'tls\leaf.key' }
if (!(Test-Path -LiteralPath $cert -PathType Leaf) -or !(Test-Path -LiteralPath $key -PathType Leaf)) { throw 'Set AGY_GW_TLS_CERT and AGY_GW_TLS_KEY to a leaf pair signed by the already trusted CA.' }
$env:AGY_GW_STATE = $state
$env:AGY_GW_TLS_CERT = [IO.Path]::GetFullPath($cert)
$env:AGY_GW_TLS_KEY = [IO.Path]::GetFullPath($key)
if (!$env:AGY_GW_FORWARD_EXE) {
  Push-Location (Join-Path $PSScriptRoot 'upstream')
  try { & go build -o (Join-Path $state 'upstream.exe') .; if ($LASTEXITCODE -ne 0) { throw 'Go build failed' } } finally { Pop-Location }
}
$node = (Get-Command node -CommandType Application).Source
$logTag = [Guid]::NewGuid().ToString('N')
$outLog = Join-Path $state ($logTag + '.out.log')
$errLog = Join-Path $state ($logTag + '.err.log')
$process = Start-Process -FilePath $node -ArgumentList ('"' + (Join-Path $PSScriptRoot 'server.mjs') + '"') -WorkingDirectory $PSScriptRoot -WindowStyle Hidden -RedirectStandardOutput $outLog -RedirectStandardError $errLog -PassThru
$port = if ($env:AGY_GW_PORT) { $env:AGY_GW_PORT } else { '8790' }
for ($i = 0; $i -lt 70; $i++) {
  $process.Refresh()
  if ($process.HasExited) { throw ('Gateway exited: ' + (Get-Content -LiteralPath $errLog -Raw)) }
  try {
    $ctl = Get-Content -LiteralPath (Join-Path $state 'control.json') -Raw -ErrorAction Stop | ConvertFrom-Json
    if ($ctl.pid -eq $process.Id -and (Invoke-RestMethod -Uri "http://127.0.0.1:$port/health" -TimeoutSec 1).ok) {
      Write-Output "AGY Gateway pid=$($process.Id) port=$port logs=$outLog"
      exit 0
    }
  } catch { Start-Sleep -Milliseconds 100 }
}
throw 'Gateway did not report healthy; inspect the log and use stop.ps1 if it is running.'
