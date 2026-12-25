# What several scripts need. GitValue, JsonWrite and WriteHistory read variables of the script that loads this file.
function Log([string]$Message) { Write-Host "[$([DateTime]::UtcNow.ToString('o'))] $Message" }
function QuoteArg([string]$Value) {
    if ($Value.Contains('"') -or $Value.Contains([char]10) -or $Value.Contains([char]13)) { throw 'Quotes/newlines are not supported in paths/arguments' }
    return '"' + $Value.TrimEnd('\') + '"'
}
function Native([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$Program failed (exit $LASTEXITCODE): $($Arguments -join ' ')" }
}
# Runs a program without a window. Returns its exit code and output, or $null when it takes longer than $TimeoutMs.
function Invoke-Captured([string]$Program, [string[]]$Arguments, [int]$TimeoutMs) {
    $encoding = New-Object Text.UTF8Encoding($false)
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $Program
    $info.Arguments = ($Arguments | ForEach-Object { QuoteArg $_ }) -join ' '
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = $encoding
    $info.StandardErrorEncoding = $encoding
    $p = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $p.StandardOutput.ReadToEndAsync()
        $stderr = $p.StandardError.ReadToEndAsync()
        if (!$p.WaitForExit($TimeoutMs)) { $p.Kill(); return $null }
        return [pscustomobject]@{exit=$p.ExitCode; stdout=$stdout.GetAwaiter().GetResult(); stderr=$stderr.GetAwaiter().GetResult().Trim()}
    } finally { $p.Dispose() }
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
# Removes a directory, but of a junction only the link and never what it points to.
function Remove-JunctionSafe([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path -Force
    $isLink = ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0
    [IO.Directory]::Delete($Path, !$isLink)
}
function Link-DirOrCopy([string]$LinkPath, [string]$TargetPath) {
    Remove-JunctionSafe $LinkPath
    $null = [IO.Directory]::CreateDirectory((Split-Path -Parent $LinkPath))
    & cmd.exe /d /c ('mklink /J "' + $LinkPath + '" "' + $TargetPath + '"') | Out-Host
    if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $LinkPath)) { return }
    Log "WARNING: NTFS junction failed for $LinkPath -> $TargetPath; falling back to directory copy"
    Copy-Item -LiteralPath $TargetPath -Destination $LinkPath -Recurse -Force
}
