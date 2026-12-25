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
  assert.match(alerts(root).join("|"), /^[^|]*连接断开[^|]*Try again$/);
  assert.doesNotMatch(textOf(root), /Reading…/);
  assert.doesNotMatch(textOf(root), loaded);
  click(button(root, "Try again"));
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
    loaded: /0 AGY accounts are set up/,
    mount: async () => {
      const { AgyLogin } = await load("/src/features/providers/AgyLogin.tsx");
      return mountWith(nodes, AgyLogin, { action: flaky({ accounts: [] }), canManage: true, fields });
    },
  },
  "ChatGPT accounts": {
    loaded: /0 ChatGPT accounts are set up/,
    mount: async () => {
      const { ChatGptLogin } = await load("/src/features/providers/ChatGptLogin.tsx");
      return mountWith(nodes, ChatGptLogin, { action: flaky({ accounts: [] }), canManage: true, fields });
    },
  },
  "MCP servers": {
    loaded: /Servers that are set up/,
    mount: async () => {
      const { createMcpDraft } = await load("/src/features/settings/drafts/createMcpDraft.ts");
      const { McpCard } = await load("/src/features/settings/cards/McpCard.tsx");
      const loadMcp = flaky({
        config: { servers: {} },
        runtime: { servers: [], tools: [], catalog_fingerprint: "0123456789abcdef0123" },
      });
      return mountWith(nodes, McpCard, { mcp: owned(() => createMcpDraft({ loadMcp })), saving: false });
    },
  },
  "cache keepalive": {
    loaded: /Keep warm while idle/,
    mount: async () => {
      const { createKeepaliveDraft } = await load("/src/features/settings/drafts/createKeepaliveDraft.ts");
      const { CacheKeepaliveCard } = await load("/src/features/settings/cards/CacheKeepaliveCard.tsx");
      const source = { loadCacheKeepalive: flaky(keepalive), saveCacheKeepalive: async (config: object) => config };
      const state = owned(() => createKeepaliveDraft(source));
      return mountWith(nodes, CacheKeepaliveCard, { state, saving: false });
    },
  },
  "quota automation": {
    loaded: /Use the quota automation/,
    mount: async () => {
      const { createQuotaDraft } = await load("/src/features/settings/drafts/createQuotaDraft.ts");
      const { QuotaAutomationCard } = await load("/src/features/settings/cards/QuotaAutomationCard.tsx");
      const source = {
        loadQuotaAutomation: flaky({ enabled: true, threshold_percent: 90, credits_fallback: false }),
        saveQuotaAutomation: async (config: object) => config,
      };
      const state = owned(() => createQuotaDraft(source));
      return mountWith(nodes, QuotaAutomationCard, { state, saving: false });
    },
  },
  "decision service": {
    loaded: /Automatic tier/,
    mount: () =>
      mountDecision({ loadDecision: flaky({ prefetch_backend: "low", api_key_env: "", configured: false }) }),
  },
};

async function mountDecision(source: object) {
  const { createDecisionDraft } = await load("/src/features/settings/drafts/createDecisionDraft.ts");
  const { DecisionCard } = await load("/src/features/settings/cards/DecisionCard.tsx");
  const decision = owned(() => createDecisionDraft({ unsupportedMethods: {}, ...source }));
  return mountWith(nodes, DecisionCard, { decision, saving: false });
}

for (const [name, card] of Object.entries(cards)) {
  test(`${name}: a failed first load offers a retry`, async (t) => {
    const { root, dispose } = await card.mount();
    t.after(dispose);
    await recovers(root, card.loaded);
  });
}

test("the Claude channel can be chosen after a failed first load", async (t) => {
  const { createChannelDraft } = await load("/src/features/settings/drafts/createChannelDraft.ts");
  const { ClaudeChannelCard } = await load("/src/features/settings/cards/ClaudeChannelCard.tsx");
  const state = owned(() =>
    createChannelDraft({
      loadClaudeChannel: flaky("sdk_harness"),
      saveClaudeChannel: async (channel: string) => channel,
    }),
  );
  const { root, dispose } = mountWith(nodes, ClaudeChannelCard, { state, canManage: true, saving: false });
  t.after(dispose);
  await settle();
  const radios = () => findAll(root, (node) => node.props.type === "radio");
  assert.ok(radios().every((radio) => radio.props.disabled));
  click(button(root, "Try again"));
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

test("the decision settings tell an old server from a lost connection", async (t) => {
  const { root, dispose } = await mountDecision({
    loadDecision: async () => {
      throw new Error("METHOD_NOT_FOUND");
    },
    unsupportedMethods: { "decision.get": true },
  });
  t.after(dispose);
  await settle();
  assert.match(alerts(root).join("|"), /This server has no settings for automatic decisions/);
});
