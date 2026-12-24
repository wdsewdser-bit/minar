import assert from "node:assert/strict";
import { test } from "node:test";
import { button, click, findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createRoot } = await load("solid-js");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

/** The first request fails like a lost connection, the next one is answered. */
function flaky<T>(value: T) {
  let calls = 0;
  return () => (calls++ ? Promise.resolve(value) : Promise.reject(new Error("连接断开")));
}

const alerts = (root: any) => findAll(root, (node) => node.props.role === "alert").map((node) => textOf(node).trim());

/** Mounts the card, expects one alert with a retry and no text that claims to be reading, and retries. */
async function recovers(root: any, loaded: RegExp) {
  await settle();
  assert.match(alerts(root).join("|"), /^[^|]*连接断开[^|]*重试$/);
  assert.doesNotMatch(textOf(root), /正在读取/);
  assert.doesNotMatch(textOf(root), loaded);
  click(button(root, "重试"));
  await settle();
  assert.match(textOf(root), loaded);
  assert.deepEqual(alerts(root), []);
}

/** Drafts belong to the settings page, so they are created outside of the card. */
const owned = <T>(create: () => T): T => createRoot(() => create());

const fields = { read: (_: string, saved: unknown) => saved, edit() {} };

const keepalive = {
  enabled: true,
  max_idle_keepalives: 1,
  subagent_max_idle_keepalives: 1,
  keepalive_interval_secs: null,
  providers: {},
  models: {},
};

const cards: Record<string, { mount: () => Promise<any>; loaded: RegExp }> = {
  "AGY accounts": {
    loaded: /已配置 0 个 AGY 账号/,
    mount: async () => {
      const { AgyLogin } = await load("/src/features/providers/AgyLogin.tsx");
      return mountWith(nodes, AgyLogin, { action: flaky({ accounts: [] }), canManage: true, fields });
    },
  },
  "ChatGPT accounts": {
    loaded: /已配置 0 个 ChatGPT 账号/,
    mount: async () => {
      const { ChatGptLogin } = await load("/src/features/providers/ChatGptLogin.tsx");
      return mountWith(nodes, ChatGptLogin, { action: flaky({ accounts: [] }), canManage: true, fields });
    },
  },
  "MCP servers": {
    loaded: /已配置服务器/,
    mount: async () => {
      const { createMcpDraft } = await load("/src/features/settings/drafts/createMcpDraft.ts");
      const { McpSettings } = await load("/src/features/settings/cards/McpCard.tsx");
      const read = flaky({
        config: { servers: {} },
        runtime: { servers: [], tools: [], catalog_fingerprint: "0123456789abcdef0123" },
      });
      const model = owned(() => createMcpDraft({ saving: false, load: read, canManage: true }));
      return mountWith(nodes, McpSettings, { model, load: read, canManage: true });
    },
  },
  "cache keepalive": {
    loaded: /开启空闲保活/,
    mount: async () => {
      const { createKeepaliveDraft } = await load("/src/features/settings/drafts/createKeepaliveDraft.ts");
      const { CacheKeepaliveSettings } = await load("/src/features/settings/cards/CacheKeepaliveCard.tsx");
      const read = flaky(keepalive);
      const state = owned(() =>
        createKeepaliveDraft(
          () => read,
          () => async (config: object) => config,
        ),
      );
      return mountWith(nodes, CacheKeepaliveSettings, { state, saving: false });
    },
  },
  "quota automation": {
    loaded: /开启额度自动化/,
    mount: async () => {
      const { createQuotaDraft } = await load("/src/features/settings/drafts/createQuotaDraft.ts");
      const { QuotaAutomationSettings } = await load("/src/features/settings/cards/QuotaAutomationCard.tsx");
      const read = flaky({ enabled: true, threshold_percent: 90, credits_fallback: false });
      const state = owned(() =>
        createQuotaDraft(
          () => read,
          () => async (config: object) => config,
        ),
      );
      return mountWith(nodes, QuotaAutomationSettings, { state, saving: false });
    },
  },
};

for (const [name, card] of Object.entries(cards)) {
  test(`${name}: a failed first load offers a retry`, async (t) => {
    const { root, dispose } = await card.mount();
    t.after(dispose);
    await recovers(root, card.loaded);
  });
}

test("the Claude channel can be chosen after a failed first load", async (t) => {
  const { createChannelDraft } = await load("/src/features/settings/drafts/createChannelDraft.ts");
  const { ClaudeChannelSettings } = await load("/src/features/settings/cards/ClaudeChannelCard.tsx");
  const state = owned(() => createChannelDraft(flaky("sdk_harness"), async (channel: string) => channel));
  const { root, dispose } = mountWith(nodes, ClaudeChannelSettings, { state, canManage: true, saving: false });
  t.after(dispose);
  await settle();
  const radios = () => findAll(root, (node) => node.props.type === "radio");
  assert.ok(radios().every((radio) => radio.props.disabled));
  click(button(root, "重试"));
  await settle();
  assert.deepEqual(
    radios().map((radio) => [radio.props.disabled, radio.props.checked]),
    [
      [false, false],
      [false, true],
      [false, false],
    ],
  );
  assert.deepEqual(alerts(root), []);
});

test("the decision settings offer a retry and tell a lost connection from an old server", async (t) => {
  const { DecisionSection } = await load("/src/features/settings/cards/DecisionCard.tsx");
  let retried = 0;
  const { root, dispose } = mountWith(nodes, DecisionSection, {
    settings: undefined,
    loadError: "连接断开",
    keyText: "",
    busy: false,
    onRefresh: () => retried++,
  });
  t.after(dispose);
  assert.match(alerts(root).join("|"), /连接断开.*重试$/);
  click(button(root, "重试"));
  assert.equal(retried, 1);
});
