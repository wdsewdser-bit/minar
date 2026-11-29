import test from 'node:test';
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {mkdtempSync, existsSync, mkdirSync, writeFileSync, readFileSync, readdirSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const repo = fileURLToPath(new URL('../', import.meta.url));
const script = path.join(repo, 'scripts/deploy.ps1');
const git = spawnSync('git', ['rev-parse', 'HEAD'], {cwd:repo, encoding:'utf8'});
assert.equal(git.status, 0, git.stderr);
const commit = git.stdout.trim();
const root = mkdtempSync(path.join(tmpdir(), 'harness-deploy-test-'));
// Fixtures/logs intentionally retained for inspection. Never use the real .harness.
console.log('Retained test fixtures:', root);
function run(name, extra = []) {
  const home = path.join(root, name, 'home');
  const releases = path.join(root, name, 'releases');
  const p = spawnSync('powershell.exe', ['-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass',
    '-File',script,commit,'-Port','18899','-HarnessHome',home,'-ReleaseRoot',releases,'-LanAddress','none',...extra],
    {cwd:repo, encoding:'utf8', timeout:30000, windowsHide:true});
  assert.ifError(p.error);
  return {p,home,releases,output:p.stdout+p.stderr};
}

test('DryRun plans deployment without creating even its home/release directories', () => {
  const r = run('dry', ['-DryRun']);
  assert.equal(r.p.status, 0, r.output);
  assert.match(r.output, /DRY RUN/);
  assert.match(r.output, /DRY RUN CLI:.*harness.exe/);
  assert.match(r.output, /USER Path only/);
  assert.match(r.output, /online SQLite and file backup -> verify\/stop owner -> start hidden/);
  assert.match(r.output, /healthz\/session\.list\/decision\.get\/cache\.keepalive\.get smoke/);
  assert.equal(existsSync(r.home), false);
  assert.equal(existsSync(r.releases), false);
});
test('Rollback without prior state fails unattended and does not create directories', () => {
  const r = run('no-previous', ['-Rollback','-DryRun']);
  assert.equal(r.p.status, 1, r.output);
  assert.match(r.output, /No previous release/);
  assert.equal(existsSync(r.home), false);
});
test('Rollback requires the expected previous commit, even in DryRun', () => {
  const home = path.join(root,'mismatch','home');
  mkdirSync(home,{recursive:true});
  const state = JSON.stringify({current:{commit},previous:{commit:'0'.repeat(40)}});
  const f = path.join(home,'deploy-state-18899.json');
  writeFileSync(f,state);
  const r = run('mismatch',['-Rollback','-DryRun']);
  assert.equal(r.p.status, 1, r.output);
  assert.match(r.output, /Rollback target mismatch/);
  assert.equal(readFileSync(f,'utf8'),state);
  assert.equal(existsSync(path.join(home,'deploy-history.jsonl')),false);
});
test('Rollback DryRun also plans CLI/PATH repointing without modifying state or user PATH', () => {
  const home=path.join(root,'rollback-plan','home');mkdirSync(home,{recursive:true});
  const exe=path.join(root,'rollback-plan','old-release','harness.exe');
  const state=JSON.stringify({current:{commit:'1'.repeat(40)},previous:{commit,exe,release:path.dirname(exe)}});
  const file=path.join(home,'deploy-state-18899.json');writeFileSync(file,state);
  const result=run('rollback-plan',['-Rollback','-DryRun']);
  assert.equal(result.p.status,0,result.output);assert.match(result.output,/Rollback target=/);
  assert.ok(result.output.includes(exe));assert.match(result.output,/DRY RUN CLI:/);
  assert.equal(readFileSync(file,'utf8'),state);assert.equal(existsSync(path.join(home,'deploy-history.jsonl')),false);
});

test('Missing mandatory commit exits without an interactive prompt', () => {
  const p = spawnSync('powershell.exe',['-NoProfile','-NonInteractive','-File',script],{encoding:'utf8',timeout:10000,windowsHide:true});
  assert.ifError(p.error);
  assert.notEqual(p.status,0);
  assert.match(p.stderr,/Commit|NonInteractive/);
});
test('Incomplete release is preserved and fails before any stop or backup', () => {
  const release = path.join(root,'incomplete','releases',commit.slice(0,12));
  mkdirSync(release,{recursive:true});
  const sentinel = path.join(release,'DO-NOT-DELETE.txt');
  writeFileSync(sentinel,'preserve');
  const r = run('incomplete');
  assert.equal(r.p.status,1,r.output);
  assert.match(r.output,/Incomplete release retained/);
  assert.equal(readFileSync(sentinel,'utf8'),'preserve');
  const rows = readFileSync(path.join(r.home,'deploy-history.jsonl'),'utf8').trim().split('\n').map(JSON.parse);
  assert.equal(rows.length,1);
  assert.equal(rows[0].result,'failed');
  assert.equal(rows[0].backup,null);
});

test('Atomic state replacement works on Windows PowerShell 5.1 and retains the previous state', () => {
  const target=path.join(root,'state-atomic.json');
  const source=readFileSync(script,'utf8');
  const func=source.slice(source.indexOf('function JsonWrite('),source.indexOf('function WriteHistory('));
  const code="$ErrorActionPreference='Stop'; $RunId='test'; $Utf8=New-Object Text.UTF8Encoding($false); "+func+
    "\nJsonWrite '"+target.replaceAll("'","''")+"' @{value=1}; JsonWrite '"+target.replaceAll("'","''")+"' @{value=2}";
  const p=spawnSync('powershell.exe',['-NoProfile','-NonInteractive','-EncodedCommand',Buffer.from(code,'utf16le').toString('base64')],{encoding:'utf8',timeout:10000,windowsHide:true});
  assert.ifError(p.error);
  assert.equal(p.status,0,p.stdout+p.stderr);
  assert.equal(JSON.parse(readFileSync(target,'utf8')).value,2);
  const backups=readdirSync(root).filter(f=>f.startsWith('state-atomic.json.')&&f.endsWith('.previous'));
  assert.equal(backups.length,1);
  assert.equal(JSON.parse(readFileSync(path.join(root,backups[0]),'utf8')).value,1);
});

function isolatedFunctionCheck(name, setup, expression, expected) {
  const source=readFileSync(script,'utf8');
  const start=source.indexOf('function '+name+'(');
  assert.ok(start>=0);
  const end=source.indexOf('\nfunction ',start+1);
  const func=source.slice(start,end<0?source.length:end);
  const code="$ErrorActionPreference='Stop'; $Port=18899; "+setup+'; '+func+
    '; try { '+expression+"; throw 'Expected rejection' } catch { if($_.Exception.Message -notlike '*"+expected+"*'){throw}; Write-Output 'Safe rejection verified' }";
  const p=spawnSync('powershell.exe',['-NoProfile','-NonInteractive','-EncodedCommand',Buffer.from(code,'utf16le').toString('base64')],{encoding:'utf8',timeout:15000,windowsHide:true});
  assert.ifError(p.error);
  assert.equal(p.status,0,p.stdout+p.stderr);
  assert.match(p.stdout,/Safe rejection verified/);
}
test('CLI install stages binary, renames old file, and modifies only mocked user PATH without duplicates', () => {
  const source=readFileSync(script,'utf8');
  const func=source.slice(source.indexOf('function InstallCli('),source.indexOf('function StartRelease('));
  const bin=path.join(root,'cli-install','bin');mkdirSync(bin,{recursive:true});
  const exe=path.join(root,'cli-install','release.exe');writeFileSync(exe,'new executable');
  writeFileSync(path.join(bin,'harness.exe'),'old locked executable placeholder');
  const quote=s=>"'"+s.replaceAll("'","''")+"'";
  const code="$ErrorActionPreference='Stop';$DryRun=$false;$RunId='test';$script:user='existing-user-dir';$script:sets=0;function Log($m){};function GetUserPath{return $script:user};function SetUserPath($v){$script:user=$v;$script:sets++};"+func+
    '\nInstallCli ([pscustomobject]@{exe='+quote(exe)+'}) '+quote(bin)+';InstallCli ([pscustomobject]@{exe='+quote(exe)+'}) '+quote(bin)+
    ';if($script:sets -ne 1){throw "duplicate PATH update"};if($script:user -ne '+quote('existing-user-dir;'+bin)+'){throw "wrong user PATH"}';
  const p=spawnSync('powershell.exe',['-NoProfile','-NonInteractive','-EncodedCommand',Buffer.from(code,'utf16le').toString('base64')],{cwd:repo,encoding:'utf8',timeout:15000,windowsHide:true});
  assert.ifError(p.error);assert.equal(p.status,0,p.stdout+p.stderr);
  assert.equal(readFileSync(path.join(bin,'harness.exe'),'utf8'),'new executable');
  assert.ok(readdirSync(bin).some(f=>f.endsWith('.previous')));
  assert.match(source,/Smoke \$NewProcess\s+InstallCli \$Target/);
  assert.match(source,/Smoke \$restored\s+InstallCli \$Previous/);
});

test('Port with multiple owners is refused before process inspection', () => {
  isolatedFunctionCheck('InspectCurrent',"function Get-HarnessListenerIds { @(101,102) }; function Get-CimInstance { throw 'must not inspect' }",'InspectCurrent $null','multiple owners');
});
test('A non-Harness owner is never adopted or stopped', () => {
  isolatedFunctionCheck('InspectCurrent',"function Get-HarnessListenerIds { @(101) }; function Get-CimInstance { param($ClassName,$Filter); [pscustomobject]@{Name='node.exe';ProcessId=101} }",'InspectCurrent $null','not an inspectable harness.exe');
});

test('retention deletes only older deploy backups of the same port', { skip: process.platform !== 'win32' }, () => {
  const root = mkdtempSync(path.join(tmpdir(), 'harness-retention-'));
  const releases = path.join(root, 'releases');
  mkdirSync(releases);
  const name = (day, port) => `backup-pre-202611${day}T000000000-abcdefabcdef-202611${day}T000000000-${port}-0123abcd`;
  const all = [name('01', 8787), name('02', 8787), name('03', 8787), name('01', 18900), 'backup-pre-manual'];
  for (const dir of all) mkdirSync(path.join(root, dir, 'pre-stop'), { recursive: true });
  const command = `$ast=[Management.Automation.Language.Parser]::ParseFile('${script}',[ref]$null,[ref]$null);
    $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Retention'},$true);
    function Log($m){}; Invoke-Expression $fn.Extent.Text; $HarnessHome='${root}'; $ReleaseRoot='${releases}'; $Port=8787; $Keep=2; Retention`;
  const run = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', command], { encoding: 'utf8' });
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(readdirSync(root).sort(), [...all.slice(1), 'releases'].sort());
  rmSync(root, { recursive: true, force: true });
});
