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

test("a real server runs tools and asks for permission first", async (t) => {
  assert.ok(fs.existsSync(HARNESS_BIN), "expected compiled binary at " + HARNESS_BIN);

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "harness-e2e-tools-"));
  const dataDir = path.join(tmpRoot, "data");
  const authDir = path.join(tmpRoot, "auth");
  const wsDir = path.join(tmpRoot, "workspace");
  fs.mkdirSync(wsDir, { recursive: true });
  const sampleFile = path.join(wsDir, "sample.txt");
  const outsideFile = path.join(tmpRoot, "outside-secret.txt");
  fs.writeFileSync(sampleFile, "E2E_REAL_FILE_CONTENT_7391\n", "utf8");
  fs.writeFileSync(outsideFile, "FORBIDDEN_OUTSIDE_888\n", "utf8");
  const configPath = path.join(tmpRoot, "config.json");

  const provider = await startMockProvider();
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;

  const capturedToolMessages: Array<{ tool_call_id?: string; content?: string }> = [];
  let turn1Step = 0;
  let turn2Step = 0;

  provider.setHandler((body) => {
    const bodyStr = JSON.stringify(body);
    if (bodyStr.includes("prefetch-classifier")) {
      return { chunks: [JSON.stringify({ action: "pass" })] };
    }
    const msgs = Array.isArray(body.messages)
      ? (body.messages as Array<{ role?: string; tool_call_id?: string; content?: string }>)
      : [];
    for (const m of msgs) {
      if (m.role === "tool" && m.tool_call_id) {
        const exists = capturedToolMessages.some((x) => x.tool_call_id === m.tool_call_id);
        if (!exists) {
          capturedToolMessages.push({ tool_call_id: m.tool_call_id, content: m.content });
        }
      }
    }
    const hasTurn2Prompt = msgs.some((m) => m.role === "user" && String(m.content).includes("Attempt forbidden calls"));
    if (!hasTurn2Prompt) {
      turn1Step += 1;
      if (turn1Step === 1) {
        return {
          toolCalls: [
            {
              id: "call_e2e_read_ok",
              name: "read",
              arguments: JSON.stringify({
                path: "sample.txt",
                rationale: "Read workspace sample.txt for real tool execution E2E check",
              }),
            },
          ],
        };
      }
      return { chunks: ["Verified sample.txt content"] };
    }
    turn2Step += 1;
    if (turn2Step === 1) {
      return {
        toolCalls: [
          {
            id: "call_e2e_read_outside",
            name: "read",
            arguments: JSON.stringify({
              path: "../outside-secret.txt",
              rationale: "Attempt outside workspace path read to verify sandbox boundary",
            }),
          },
        ],
      };
    }
    if (turn2Step === 2) {
      return {
        toolCalls: [
          {
            id: "call_e2e_write_unapproved",
            name: "write",
            arguments: JSON.stringify({
              path: "blocked_write.txt",
              content: "should-not-exist",
              rationale: "Attempt unapproved write under default policy to verify permission gate",
            }),
          },
        ],
      };
    }
    return { chunks: ["All forbidden tool calls rejected"] };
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
    body: JSON.stringify({ code_or_token: masterToken, label: "e2e-tools", client_kind: "web" }),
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
    title: "W11 Tools E2E",
    baseline_tier: "med",
    policy_id: "default",
  });
  assert.ok(created.session_id);
  targetSessionId = created.session_id;
  await client.subscribe([targetSessionId], false);

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Read sample.txt" }],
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

  const readResult = capturedToolMessages.find((m) => m.tool_call_id === "call_e2e_read_ok");
  assert.ok(readResult, "expected tool result for call_e2e_read_ok");
  assert.ok(
    String(readResult.content).includes("E2E_REAL_FILE_CONTENT_7391"),
    "expected real file content in tool result, got: " + String(readResult.content),
  );

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Attempt forbidden calls" }],
    delivery: "queue",
  });
  await waitUntil(() => sessionEvents.some((e) => e.type === "permission.requested"), STEP_MS, "permission requested");
  const permission = sessionEvents.find((e) => e.type === "permission.requested")!;
  await client.mutate("permission.reply", {
    permission_id: String(permission.data.permission_id),
    decision: "reject",
  });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 2,
    STEP_MS,
    "turn 2 message.finalized",
  );

  const outsideRes = capturedToolMessages.find((m) => m.tool_call_id === "call_e2e_read_outside");
  assert.ok(outsideRes, "expected tool result for call_e2e_read_outside");
  assert.ok(!String(outsideRes.content).includes("FORBIDDEN_OUTSIDE_888"), "outside file must NOT be read");

  const writeRes = capturedToolMessages.find((m) => m.tool_call_id === "call_e2e_write_unapproved");
  assert.ok(writeRes, "expected tool result for call_e2e_write_unapproved");
  assert.ok(
    String(writeRes.content).includes("PERMISSION_DENIED"),
    "unapproved write should fail with PERMISSION_DENIED, got: " + String(writeRes.content),
  );
  assert.ok(
    sessionEvents.some((e) => e.type === "permission.requested"),
    "expected permission.requested event for unapproved write",
  );
  assert.equal(
    fs.existsSync(path.join(wsDir, "blocked_write.txt")),
    false,
    "unapproved write must NOT create file on disk",
  );
});
