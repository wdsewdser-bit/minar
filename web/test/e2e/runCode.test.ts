import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import type { DurableEvent } from "../../src/types.ts";
import { freePort } from "../helpers/freePort.ts";
import {
  createAuthWebSocketImpl,
  HARNESS_BIN,
  REPO_ROOT,
  removeDirWithRetry,
  STEP_MS,
  sleep,
  startMockProvider,
  stopChild,
  waitForServerReady,
} from "../helpers/serve.ts";

test("a real server runs code that reads files and stays isolated", async (t) => {
  assert.ok(fs.existsSync(HARNESS_BIN), "expected compiled binary at " + HARNESS_BIN);

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "harness-e2e-w12-"));
  const dataDir = path.join(tmpRoot, "data");
  const authDir = path.join(tmpRoot, "auth");
  const wsDir = path.join(tmpRoot, "workspace");
  fs.mkdirSync(wsDir, { recursive: true });
  const targetFile = path.join(wsDir, "secret_note.txt");
  fs.writeFileSync(targetFile, "W12_REAL_RUN_CODE_CONTENT_9021\n", "utf8");
  const configPath = path.join(tmpRoot, "config.json");

  const provider = await startMockProvider();
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;

  const capturedToolMessages: Array<{ tool_call_id: string; content: unknown }> = [];
  const advertisedToolNames: string[][] = [];
  let turn1Step = 0;
  let turn2Step = 0;

  provider.setHandler((body) => {
    const bodyStr = JSON.stringify(body);
    if (bodyStr.includes("prefetch-classifier")) {
      return { chunks: [JSON.stringify({ action: "pass" })] };
    }
    if (Array.isArray(body.tools)) {
      const names = (body.tools as Array<{ function?: { name?: string }; name?: string }>)
        .map((tool) => tool.function?.name ?? tool.name ?? "")
        .filter(Boolean);
      advertisedToolNames.push(names);
    }
    const msgs = Array.isArray(body.messages)
      ? (body.messages as Array<{ role?: string; tool_call_id?: string; content?: unknown }>)
      : [];
    for (const m of msgs) {
      if (m.role === "tool" && m.tool_call_id) {
        if (!capturedToolMessages.some((x) => x.tool_call_id === m.tool_call_id)) {
          capturedToolMessages.push({ tool_call_id: m.tool_call_id, content: m.content });
        }
      }
    }
    const isTurn2 = msgs.some((m) => m.role === "user" && String(m.content).includes("Verify VM isolation"));
    if (!isTurn2) {
      turn1Step += 1;
      if (turn1Step === 1) {
        return {
          toolCalls: [
            {
              id: "call_w12_run_1",
              name: "run_code",
              arguments: JSON.stringify({
                rationale: "Read secret_note.txt with h.read and set a global variable in VM",
                code: "globalThis.w12CrossTurnSecret = 'LEAKED_999'; const f = await h.read('secret_note.txt'); return f.content;",
              }),
            },
          ],
        };
      }
      return { chunks: ["Turn 1 run_code complete"] };
    }

    turn2Step += 1;
    if (turn2Step === 1) {
      return {
        toolCalls: [
          {
            id: "call_w12_run_2",
            name: "run_code",
            arguments: JSON.stringify({
              rationale: "Verify global variable from previous run_code call is undefined",
              code: "return { globalType: typeof globalThis.w12CrossTurnSecret, bareType: typeof w12CrossTurnSecret };",
            }),
          },
        ],
      };
    }
    return { chunks: ["Turn 2 isolation verified"] };
  });

  const configJson = {
    schema_version: 17,
    providers: [
      {
        id: "mock-openai",
        kind: "chat_completions",
        base_url: provider.url,
        api_key_env: "HARNESS_E2E_MOCK_KEY",
        models: ["mock-model"],
      },
    ],
    tiers: {
      low: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "off" } },
      med: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "medium" } },
      high: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "high" } },
      xhigh: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "xhigh" } },
    },
  };
  fs.writeFileSync(configPath, JSON.stringify(configJson, null, 2), "utf8");

  const stderrBuf: string[] = [];
  const child = spawn(
    HARNESS_BIN,
    [
      "serve",
      "--no-open",
      "--port",
      String(port),
      "--data-dir",
      dataDir,
      "--auth-dir",
      authDir,
      "--config",
      configPath,
    ],
    {
      cwd: REPO_ROOT,
      env: { ...process.env, HARNESS_E2E_MOCK_KEY: "e2e-mock-secret" },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  child.stderr?.on("data", (chunk) => stderrBuf.push(String(chunk)));

  let client: HarnessRpcClient | null = null;
  t.after(async () => {
    client?.disconnect();
    await stopChild(child);
    await provider.close();
    await removeDirWithRetry(tmpRoot);
  });

  await waitForServerReady(child, port, stderrBuf);
  const masterToken = fs.readFileSync(path.join(authDir, "auth.key"), "utf8").trim();
  const pairRes = await fetch(`${origin}/auth/pair/consume`, {
    method: "POST",
    headers: { Origin: origin, "Content-Type": "application/json" },
    body: JSON.stringify({ code_or_token: masterToken, label: "e2e-w12", client_kind: "web" }),
  });
  assert.equal(pairRes.status, 200);
  const cookie = pairRes.headers.get("set-cookie")!.split(";")[0].trim();

  const sessionEvents: DurableEvent[] = [];
  let targetSessionId = "";
  let wake: (() => void) | null = null;
  const waitUntil = async (pred: () => boolean, timeoutMs = STEP_MS, label = "cond") => {
    const deadline = Date.now() + timeoutMs;
    while (!pred()) {
      const rem = deadline - Date.now();
      if (rem <= 0) throw new Error(`Timed out waiting for ${label}`);
      await Promise.race([
        new Promise<void>((r) => {
          wake = r;
        }),
        sleep(Math.min(rem, 100)),
      ]);
    }
  };

  client = new HarnessRpcClient({
    url: `ws://127.0.0.1:${port}/rpc`,
    WebSocketImpl: createAuthWebSocketImpl(origin, cookie, () => {}),
    onNotification: (note) => {
      if (note.type === "baseline.commit") {
        for (const evt of note.baseline.timeline) {
          if (evt.stream_id === targetSessionId) sessionEvents.push(evt);
        }
      } else if (note.type === "event" && note.event.stream_id === targetSessionId) {
        sessionEvents.push(note.event);
      }
      if (wake) {
        const r = wake;
        wake = null;
        r();
      }
    },
  });
  await client.connect();

  const created = await client.mutate("session.create", {
    workspace_id: wsDir,
    title: "W12 run_code E2E",
    baseline_tier: "med",
    policy_id: "default",
  });
  assert.ok(created.session_id);
  targetSessionId = created.session_id;
  await client.subscribe([targetSessionId], false);

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Read secret_note.txt via run_code" }],
    delivery: "queue",
  });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 1,
    STEP_MS,
    "turn 1 message.finalized",
  );

  assert.ok(advertisedToolNames.length >= 1);
  assert.ok(
    advertisedToolNames[0].includes("run_code"),
    "ultra_saver must advertise run_code, got: " + JSON.stringify(advertisedToolNames[0]),
  );

  const run1Res = capturedToolMessages.find((m) => m.tool_call_id === "call_w12_run_1");
  assert.ok(run1Res, "expected tool result for call_w12_run_1");
  const returnPrefix = "[run_code] return: ";
  const returned = (content: unknown) => {
    const note = String(content)
      .split("\n")
      .findLast((l) => l.startsWith(returnPrefix));
    assert.ok(note, "expected a return note in: " + String(content));
    return note.slice(returnPrefix.length);
  };
  assert.equal(returned(run1Res.content), "W12_REAL_RUN_CODE_CONTENT_9021");

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Verify VM isolation" }],
    delivery: "queue",
  });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 2,
    STEP_MS,
    "turn 2 message.finalized",
  );

  const run2Res = capturedToolMessages.find((m) => m.tool_call_id === "call_w12_run_2");
  assert.ok(run2Res, "expected tool result for call_w12_run_2");
  assert.deepEqual(JSON.parse(returned(run2Res.content)), { globalType: "undefined", bareType: "undefined" });
});
