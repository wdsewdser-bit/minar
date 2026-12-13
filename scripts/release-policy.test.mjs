// Evaluate only pure planning functions; no deployment, process inspection or deletion.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

test('cleanup excludes recorded rollback, current, keeper and newest N', () => {
  const script = fileURLToPath(new URL('./disk-check.ps1', import.meta.url));
  const code = `$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$ast = [Management.Automation.Language.Parser]::ParseFile($env:PLAN_SCRIPT,[ref]$null,[ref]$null)
foreach ($fn in $ast.FindAll({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -in @('Add-ReleaseReference','Add-RecordedReleases','Get-ReleasePlan')},$true)) { Invoke-Expression $fn.Extent.Text }
$rows = @(1..6 | ForEach-Object { [pscustomobject]@{Name="$_"; FullName=(Join-Path $PWD "$_"); CreationTimeUtc=$_; Attributes=16} })
$refs = @{}
Add-RecordedReleases $refs ([pscustomobject]@{current=@{release=$rows[0].FullName};previous=@{release=$rows[1].FullName}} | ConvertTo-Json | ConvertFrom-Json) 'state'
Add-RecordedReleases $refs ([pscustomobject]@{previous_brain_release=$rows[2].FullName}) 'keeper'
$plan = @(Get-ReleasePlan $rows $refs 2)
$eligible = @($plan | Where-Object Eligible)
if ($plan.Count -ne 6 -or $eligible.Count -ne 1 -or $eligible[0].Path -ne $rows[3].FullName) { throw ($plan | ConvertTo-Json) }
`;
  const result = spawnSync(process.platform === 'win32' ? 'powershell.exe' : 'pwsh',
    ['-NoProfile', '-NonInteractive', '-EncodedCommand', Buffer.from(code, 'utf16le').toString('base64')],
    { env: { ...process.env, PLAN_SCRIPT: script }, encoding: 'utf8' });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stdout + result.stderr);
});
