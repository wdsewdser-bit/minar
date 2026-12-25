import assert from "node:assert/strict";
import test from "node:test";
import { serve } from "../../bridge/test/listen.mjs";
import { load, powerShellOutput, windowsOnly } from "./powershell.mjs";
import { tempDir } from "./temp-dir.mjs";

test("a server counts as responsive only when /healthz answers in time", windowsOnly, async (t) => {
  const healthy = await serve(t, (_req, res) => res.end("{}"));
  const failing = await serve(t, (_req, res) => res.writeHead(500).end());
  const deadlocked = await serve(t, () => {});
  const ports = [healthy, failing, deadlocked].map((origin) => new URL(origin).port);
  const out = await powerShellOutput(`
    ${load("deploy/lib/instance.ps1")}
    $free = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0); $free.Start(); $closed = $free.LocalEndpoint.Port; $free.Stop()
    foreach ($port in @(${ports.join(", ")}, $closed)) { Test-HarnessResponsive $port 1000 }
  `);
  assert.deepEqual(out.trim().split(/\r?\n/), ["True", "False", "False", "False"]);
});

test("a switch that is off is refused where it would be lost", windowsOnly, async () => {
  const out = await powerShellOutput(`
    ${load("deploy/lib/instance.ps1")}
    function Test-HarnessInJob { $true }
    try { Invoke-HarnessOutsideJob 'none.ps1' @{ RequireClaudeReady = [switch]$false } '${tempDir("instance")}' } catch { $_.Exception.Message }
  `);
  assert.match(out, /^-RequireClaudeReady:\$false does not work /);
});

test("a server that ends at its start is reported with its exit code", windowsOnly, async () => {
  const dir = tempDir("instance");
  const out = await powerShellOutput(`
    ${load("deploy/lib/instance.ps1")}
    $descriptor = @{ exe = '${process.execPath}'; arguments = '-e process.exit(3)'; working_dir = '${dir}' }
    $running = Start-HarnessInstance $descriptor (Join-Path '${dir}' 'server')
    $null = $running.process.WaitForExit(30000)
    try { Wait-HarnessHealth $running 1 5 } catch { $_.Exception.Message }
  `);
  assert.match(out, /^Process exited \(3\); see /);
});
