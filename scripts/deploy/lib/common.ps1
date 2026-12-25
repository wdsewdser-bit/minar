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
function FormatByteSize([long]$Bytes) {
    if ($Bytes -ge 1GB) { return ('{0:N2} GB' -f ($Bytes / 1GB)) }
    if ($Bytes -ge 1MB) { return ('{0:N2} MB' -f ($Bytes / 1MB)) }
    if ($Bytes -ge 1KB) { return ('{0:N2} KB' -f ($Bytes / 1KB)) }
    return "$Bytes B"
}
