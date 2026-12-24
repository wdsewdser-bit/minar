import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { compareSeq, isChoiceOverrideActive } from "../src/interactionCore.ts";
import { directoryReplyIsCurrent, HarnessRpcClient } from "../src/rpcCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import { hasRunningSubagent, SubagentRefreshGate, shouldPollSubagents } from "../src/subagentCore.ts";
import type { SubagentItem, TierBindingTarget } from "../src/types.ts";

// W1: 断线期间主区不禁用，Composer 仍可输入，按发送/Enter 走已断开提示且不发 RPC
test("W1: disconnected main region keeps composer editable and blocks send/stop RPCs", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const composer = readFileSync(new URL("../src/Composer.tsx", import.meta.url), "utf8");

  assert.ok(app.includes('<fieldset class="auth-controls" data-region="main">'));
  assert.ok(!app.includes('<fieldset class="auth-controls" disabled={!ready()} data-region="main"'));
  assert.ok(app.includes("disconnected={!ready()}"));
  assert.ok(app.includes('sendUnsupported={!ready() || isUnsupported("turn.send")}'));
  assert.ok(app.includes("onBlockedSend={(reason) => setActionFeedback(blockedSendMessage(reason))}"));

  assert.match(
    composer,
    /if \(props\.sendUnsupported\) \{\s*props\.onBlockedSend\?\.\(props\.disconnected \? "disconnected" : "unsupported"\);\s*return;\s*\}/,
  );
  assert.ok(
    composer.includes("disabled={props.disconnected || props.stopping || !props.running || props.stopUnsupported}"),
  );
});

// W2: 子代理轮询依赖布尔 memo，且按 session 在途去重
test("W2: subagent polling helpers and per-session in-flight gate", () => {
  const runningItem = { subagent_id: "s1", state: "running" } as SubagentItem;
  const doneItem = { subagent_id: "s2", state: "completed" } as SubagentItem;

  assert.equal(hasRunningSubagent([]), false);
  assert.equal(hasRunningSubagent([doneItem]), false);
  assert.equal(hasRunningSubagent([doneItem, runningItem]), true);

  assert.equal(shouldPollSubagents(false, [runningItem]), false);
  assert.equal(shouldPollSubagents(true, [doneItem]), false);
  assert.equal(shouldPollSubagents(true, [runningItem]), true);

  const gate = new SubagentRefreshGate();
  assert.equal(gate.tryEnter(""), false);
  assert.equal(gate.tryEnter("sess-1"), true);
  assert.equal(gate.isInFlight("sess-1"), true);
  assert.equal(gate.tryEnter("sess-1"), false);
  assert.equal(gate.tryEnter("sess-2"), true);
  gate.leave("sess-1");
  assert.equal(gate.isInFlight("sess-1"), false);
  assert.equal(gate.tryEnter("sess-1"), true);

  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.ok(app.includes("const hasRunningSubagentInList = createMemo("));
  assert.ok(app.includes("const subagentTimerNeeded = createMemo("));
  assert.ok(app.includes("if (!sid || !hasRunningSubagentInList()) return;"));
  assert.ok(app.includes("if (!subagentTimerNeeded()) return;"));
});

// W3: 模型选择覆盖仅在视图 lastSeq 追上本次修改前有效
test("W3: session choice override expires once view lastSeq catches up", () => {
  const target: TierBindingTarget = {
    provider_id: "openai",
    model_id: "gpt-5",
    default_thinking: "high",
  };
  const override = { target, seq: "9007199254740995" }; // > Number.MAX_SAFE_INTEGER

  assert.equal(compareSeq("9007199254740994", "9007199254740995"), -1);
  assert.equal(compareSeq("9007199254740995", "9007199254740995"), 0);
  assert.equal(compareSeq("9007199254740996", "9007199254740995"), 1);

  assert.equal(isChoiceOverrideActive(undefined, "10"), false);
  assert.equal(isChoiceOverrideActive(override, undefined), true);
  assert.equal(isChoiceOverrideActive(override, "9007199254740994"), true);
  assert.equal(isChoiceOverrideActive(override, "9007199254740995"), false);
  assert.equal(isChoiceOverrideActive(override, "9007199254740996"), false);
});

// W4: 手机底栏保持一行（右组不换行，只缩模型名），极窄时整条换行兜底，按钮尺寸不变
test("W4: mobile composer bar stays on one row, wraps only as a fallback, and keeps button sizes", () => {
  const css = readFileSync(new URL("../src/styles.css", import.meta.url), "utf8");
  const mobileIdx = css.lastIndexOf("@media (max-width: 767px)");
  assert.ok(mobileIdx !== -1, "mobile media query missing");
  const mobileBlock = css.slice(mobileIdx, mobileIdx + 900);

  assert.match(mobileBlock, /\.composer-bar\s*\{[^}]*flex-wrap:\s*wrap/);
  assert.match(mobileBlock, /\.composer-actions\s*\{[^}]*flex-wrap:\s*nowrap/);
  assert.match(mobileBlock, /\.mt-pill\s*\{[^}]*flex:\s*0 1 auto/);
  assert.match(mobileBlock, /\.send-btn\s*\{[^}]*width:\s*40px;\s*height:\s*40px/);
  assert.match(mobileBlock, /\.stop-btn\.active\s*\{[^}]*height:\s*36px/);
});

// W5: initialize 失败后主动关闭 socket 并安排重连
test("W5: initialize failure closes socket with 4003 and schedules reconnect", async () => {
  class FakeWebSocket {
    static instances: FakeWebSocket[] = [];
    readyState = 0;
    binaryType = "blob";
    sent: string[] = [];
    closedWith: Array<{ code?: number; reason?: string }> = [];
    private listeners = new Map<string, Array<(ev: any) => void>>();

    url: string;
    protocols?: string[];
    constructor(url: string, protocols?: string[]) {
      this.url = url;
      this.protocols = protocols;
      FakeWebSocket.instances.push(this);
    }

    addEventListener(type: string, fn: (ev: any) => void) {
      const list = this.listeners.get(type) ?? [];
      list.push(fn);
      this.listeners.set(type, list);
    }

    send(data: string) {
      this.sent.push(data);
    }

    open() {
      this.readyState = 1;
      for (const fn of this.listeners.get("open") ?? []) fn({});
    }

    receive(obj: unknown) {
      const data = JSON.stringify(obj);
      for (const fn of this.listeners.get("message") ?? []) fn({ data });
    }

    close(code?: number, reason?: string) {
      this.closedWith.push({ code, reason });
      if (this.readyState === 3) return;
      this.readyState = 3;
      for (const fn of this.listeners.get("close") ?? []) fn({ code, reason });
    }
  }

  FakeWebSocket.instances = [];
  const statuses: string[] = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: FakeWebSocket as any,
    reconnectDelayMs: 15,
    maxReconnectDelayMs: 15,
    onStatusChange: (status) => statuses.push(status),
  });

  const connectP = client.connect();
  const ws1 = FakeWebSocket.instances[0];
  ws1.open();
  const initReq = JSON.parse(ws1.sent[0]);
  assert.equal(initReq.method, "initialize");

  ws1.receive({
    jsonrpc: "2.0",
    id: initReq.id,
    error: { code: -32600, message: "bad protocol", data: { code: "BAD_PROTOCOL" } },
  });

  await assert.rejects(connectP, /bad protocol/);
  assert.deepEqual(ws1.closedWith, [{ code: 4003, reason: "initialize failed" }]);
  assert.ok(statuses.includes("error"));
  assert.ok(statuses.includes("disconnected"));

  // Wait for scheduled reconnect to create a second WebSocket instance
  await new Promise((r) => setTimeout(r, 40));
  assert.ok(FakeWebSocket.instances.length >= 2, "expected reconnect to open a new socket");

  client.disconnect();
});

test("stale session.list reply does not replace the workspace list", () => {
  // 首次（尚无水位）和旧服务端（不带水位）都照常应用 / First reply and watermark-less servers always apply.
  assert.equal(directoryReplyIsCurrent("5", undefined), true);
  assert.equal(directoryReplyIsCurrent(undefined, "9"), true);
  assert.equal(directoryReplyIsCurrent("9", "9"), true);
  assert.equal(directoryReplyIsCurrent("10", "9"), true);
  // 数值比较而不是字符串比较 / Numeric, not lexical.
  assert.equal(directoryReplyIsCurrent("9", "10"), false);
  assert.equal(directoryReplyIsCurrent("90071992547409931", "90071992547409930"), true);

  // 新建会话后的刷新先到（水位 12，含新目录），自动刷新的旧回包后到（水位 10，不含）。
  // The post-create refresh lands first; the older automatic refresh lands later.
  const fresh = [
    { workspace_id: "default", path_display: "~" },
    { workspace_id: "new", path_display: "D:/new" },
  ];
  const stale = [{ workspace_id: "default", path_display: "~" }];
  let applied: string | undefined;
  let state = createInitialState();
  for (const reply of [
    { gseq: "12", workspaces: fresh },
    { gseq: "10", workspaces: stale },
  ]) {
    const current = directoryReplyIsCurrent(reply.gseq, applied);
    state = reduceState(state, {
      type: "session.directory_synced",
      items: [],
      workspaces: current ? reply.workspaces : undefined,
      openedArchive: null,
    });
    if (current) applied = reply.gseq;
  }
  assert.deepEqual(
    state.workspaces.map((w) => w.workspace_id),
    ["default", "new"],
  );
  assert.equal(applied, "12");

  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /workspaces: current \? directory\?\.workspaces : undefined/);
});
