import assert from "node:assert/strict";
import { test } from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import {
  bootstrapSessionSubscription,
  directoryReplyIsCurrent,
  refreshProviderCatalog,
} from "../../src/rpc/history.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { answer, connectedClient, nextTurn, requestMethod, syncBaseline } from "../helpers/connectedClient.ts";
import { type FakeSocket, fakeSockets } from "../helpers/fakeSocket.ts";

test("the chosen timeline is replayed before a slow catalog answers, also after a reconnect", async () => {
  const { Socket, sockets } = fakeSockets();
  let applied = 0;
  let catalogSettled = false;
  let reconnect: Promise<unknown> | undefined;
  let picked = "open";
  const boot = () =>
    bootstrapSessionSubscription(client, {
      onProviders: () => {
        applied |= 1;
      },
      onTiers: () => {
        applied |= 2;
      },
      onCatalogSettled: (loaded) => {
        catalogSettled = loaded;
      },
      applyDirectory: () => {
        applied |= 4;
      },
      activeSession: () => picked,
    });
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: Socket,
    reconnectDelayMs: 1,
    onReconnect: async () => {
      reconnect = boot();
      await reconnect;
    },
  });
  const initialize = (ws: FakeSocket) => {
    ws.open();
    assert.equal(requestMethod(ws, 0), "initialize");
    answer(ws, 0, { log_epoch: "epoch-1", capabilities: {} });
  };
  const replay = async (ws: FakeSocket, id: string | null) => {
    assert.deepEqual(
      ws.sent.map((req) => JSON.parse(req).method),
      ["initialize", "session.list", "provider.list", "tier.list"],
    );
    assert.deepEqual(JSON.parse(ws.sent[1]).params, { limit: 500 });
    answer(ws, 1, {
      items: [
        { session_id: "archived", archived: true },
        { session_id: "other" },
        { session_id: "open" },
        { session_id: "legacy-archived", state: "archived" },
      ],
    });
    await nextTurn();
    assert.equal(applied, 4, "directory is applied without waiting for either catalog reply");
    const sub = JSON.parse(ws.sent[4]);
    assert.equal(sub.method, "event.subscribe");
    assert.deepEqual(sub.params, { session_ids: id ? [id] : [], include_global: true, mode: "baseline" });
    answer(ws, 4, { subscription_key: id ?? "global", mode: "baseline", cut_gseq: "12" });
    syncBaseline(ws, id ?? "global");
  };
  const catalog = async (ws: FakeSocket) => {
    assert.equal(catalogSettled, false);
    answer(ws, 3, { tiers: [], available_models: [] });
    answer(ws, 2, { items: [] });
    await nextTurn();
    assert.equal(applied, 7);
    assert.equal(catalogSettled, true);
  };
  try {
    const connected = client.connect();
    const ws = sockets[0];
    initialize(ws);
    await connected;
    const first = boot();
    void first.catch(() => {}); // If a wire assertion fails, disconnect also rejects bootstrap.
    await replay(ws, "open");
    assert.deepEqual(await first, { count: 4, listSupported: true });
    await catalog(ws);

    picked = "archived";
    applied = 0;
    catalogSettled = false;
    ws.close(1006, "link lost");
    await nextTurn();
    const next = sockets[1];
    initialize(next);
    await nextTurn();
    await replay(next, null);
    await reconnect;
    await catalog(next);
  } finally {
    client.disconnect();
  }
});

test("a late catalog answer never replaces newer providers and tiers", async () => {
  const { client, ws } = await connectedClient();
  const received: string[] = [];
  const targets = {
    onProviders: (rows: any[]) => {
      received.push(rows[0].provider_id);
    },
    onTiers: (_: any[], models: any[]) => {
      received.push(models[0].model_id);
    },
  };
  try {
    const older = refreshProviderCatalog(client, targets);
    const newer = refreshProviderCatalog(client, targets);
    answer(ws, 3, { items: [{ provider_id: "new provider" }] });
    answer(ws, 4, { tiers: [], available_models: [{ model_id: "new model" }] });
    await newer;
    answer(ws, 1, { items: [{ provider_id: "old provider" }] });
    answer(ws, 2, { tiers: [], available_models: [{ model_id: "old model" }] });
    await older;
    assert.deepEqual(received, ["new provider", "new model"]);
  } finally {
    client.disconnect();
  }
});

test("only global events are followed when there is no session to open", async () => {
  for (const unsupported of [false, true]) {
    const { client, ws } = await connectedClient();
    try {
      const boot = bootstrapSessionSubscription(client, {
        onProviders: () => {},
        onTiers: () => {},
        applyDirectory: () => {},
        activeSession: () => "archive",
      });
      answer(ws, 2, { items: [] });
      answer(ws, 3, { tiers: [], available_models: [] });
      if (unsupported) {
        ws.receive({
          jsonrpc: "2.0",
          id: JSON.parse(ws.sent[1]).id,
          error: {
            code: -32007,
            message: "CAPABILITY_UNSUPPORTED",
            data: { code_name: "CAPABILITY_UNSUPPORTED" },
          },
        });
      } else answer(ws, 1, { items: [{ session_id: "archive", archived: true }] });
      await nextTurn();
      assert.deepEqual(JSON.parse(ws.sent[4]).params.session_ids, []);
      answer(ws, 4, { subscription_key: "global", mode: "baseline", cut_gseq: "12" });
      syncBaseline(ws, "global");
      assert.deepEqual(await boot, { count: unsupported ? 0 : 1, listSupported: !unsupported });
    } finally {
      client.disconnect();
    }
  }
});

test("a late session list does not replace the workspaces", () => {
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
});
