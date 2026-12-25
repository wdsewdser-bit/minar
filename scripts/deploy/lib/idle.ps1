function Read-DeployBusy([int]$TimeoutMs) {
    $program = (Get-Command node -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $program
    $info.Arguments = "$(QuoteArg (Join-Path $PSScriptRoot '../../deploy-busy.mjs')) $(QuoteArg $HarnessHome)"
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $p.StandardOutput.ReadToEndAsync()
        $stderr = $p.StandardError.ReadToEndAsync()
        if (!$p.WaitForExit($TimeoutMs)) {
            $p.Kill()
            throw 'Busy probe timed out; deployment postponed'
        }
        if ($p.ExitCode -ne 0) { throw 'Cannot read live activity from the instance database; deployment postponed' }
        $counts = $stdout.GetAwaiter().GetResult() | ConvertFrom-Json
        foreach ($key in @('parent_runs','child_runs','background_jobs','pending_inputs')) {
            $field = $counts.PSObject.Properties[$key]
            if (!$field -or (($field.Value -isnot [int]) -and ($field.Value -isnot [long])) -or $field.Value -lt 0) {
                throw 'Invalid busy probe result; deployment postponed'
            }
        }
        return $counts
    } finally { $p.Dispose() }
}
function Wait-DeployIdle($Owner, [int]$Seconds) {
    if (!$Owner -or $Force) { return }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $budget = [long]$Seconds * 1000
    do {
        $probeMs = if ($Seconds -eq 0) { 3000 } else { [int][Math]::Min(3000, [Math]::Max(1, $budget - $clock.ElapsedMilliseconds)) }
        $counts = Read-DeployBusy $probeMs
        if ($counts.parent_runs -eq 0 -and $counts.child_runs -eq 0 -and
            $counts.background_jobs -eq 0 -and $counts.pending_inputs -eq 0) { return }
        $reason = "parent runs=$($counts.parent_runs), child runs=$($counts.child_runs), background jobs=$($counts.background_jobs), accepted inputs=$($counts.pending_inputs)"
        $blockers = if ($counts.PSObject.Properties['blockers']) { $counts.blockers } else { @() }
        $named = @($blockers | Where-Object { $_ } | ForEach-Object { "session_id=$($_.session_id) job_id=$($_.job_id) kind=$($_.kind)" })
        if ($named.Count -gt 0) {
            $more = if ($counts.background_jobs -gt $named.Count) { "; +$($counts.background_jobs - $named.Count) more" } else { '' }
            $reason += "; blocking jobs: $($named -join '; ')$more"
        }
        $remaining = $budget - $clock.ElapsedMilliseconds
        if ($remaining -le 0) { throw "Active work ($reason); deployment postponed" }
        Log "Waiting for idle ($reason)"
        Start-Sleep -Milliseconds ([int][Math]::Min(1000, $remaining))
        if ($clock.ElapsedMilliseconds -ge $budget) { throw "Active work ($reason); deployment postponed" }
    } while ($true)
}
