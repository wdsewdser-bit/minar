import assert from "node:assert/strict";
import test from "node:test";
import { serve } from "../../bridge/test/listen.mjs";
import { load, powerShellOutput, windowsOnly } from "./powershell.mjs";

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
