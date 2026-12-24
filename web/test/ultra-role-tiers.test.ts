import assert from "node:assert/strict";
import { after, test } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { PRESET_FEATURES, setUltraRoleTier, TIER_ORDER } from "../src/settingsCore.ts";
import { buildCreateSessionParams } from "../src/stateCore.ts";
import type { Tier, TierBindingInfo, UltraDefaultTiers } from "../src/types.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { Settings } = await vite.ssrLoadModule("/src/Settings.tsx");
const defaults: UltraDefaultTiers = { main: "high", lead: "med", one_shot: "low", resident: "med", review: "high" };
const tiers: TierBindingInfo[] = TIER_ORDER.map((tier, n) => ({
  tier,
  primary: {
    provider_id: "demo",
    model_id: `model-${tier}`,
    default_thinking: (["off", "low", "high", "max"] as const)[n],
  },
}));
const render = (roles: UltraDefaultTiers) =>
  renderToString(() =>
    Settings({
      section: "tiers",
      ultraDefaultTiers: roles,
      tiers,
      providers: [],
      availableModels: [],
      unsupportedMethods: {},
      advertisedMethods: ["features.set", "tier.set"],
      features: PRESET_FEATURES.balanced,
      activePreset: "balanced",
      onSaveUltraDefaultTiers: async () => {},
    }),
  ).replace(/<!--.*?-->/gs, "");

test("settings: each Ultra dropdown resolves its own tier's model and default thinking, beside the four bindings", () => {
  const html = render(defaults);
  const marker = 'aria-label="Ultra 角色默认档位"';
  assert.ok(html.indexOf('data-tier="xhigh"') >= 0 && html.indexOf(marker) > html.indexOf('data-tier="xhigh"'));
  const rows = html.slice(html.indexOf(marker)).split('data-ultra-role="').slice(1);
  assert.equal(rows.length, 5);
  for (const [n, [role, tier]] of Object.entries(defaults).entries()) {
    const row = rows[n];
    assert.ok(row.startsWith(role + '"'));
    assert.ok(
      row.includes(`demo/model-${tier} · 默认思考：${{ high: "高", med: "低", low: "关闭", xhigh: "最高" }[tier]}`),
    );
    assert.match(row, /aria-haspopup="listbox"/);
    assert.match(row, new RegExp('aria-selected="true"[^>]*data-value="' + tier + '"'));
  }
});

test("changing each role leaves the others' values and model previews unchanged", () => {
  for (const k of Object.keys(defaults) as Array<keyof UltraDefaultTiers>) {
    const edited = setUltraRoleTier(defaults, k, "xhigh");
    assert.deepEqual(edited, { ...defaults, [k]: "xhigh" });
    const rows = render(edited).split('data-ultra-role="').slice(1);
    for (const row of rows) {
      const role = row.split('"', 1)[0] as keyof UltraDefaultTiers;
      assert.ok(row.includes(`demo/model-${role === k ? "xhigh" : defaults[role]}`));
    }
  }
});

test("new Ultra starts without the UI's ordinary default tier in either workspace mode", () => {
  for (const mode of ["existing", "custom"] as const) {
    const args = {
      mode,
      title: "demo",
      defaultTitle: "Session",
      selectedWorkspaceId: "demo",
      customWorkspacePath: "demo",
      baselineTier: "med" as Tier,
    };
    const ordinary = buildCreateSessionParams(args);
    const ultra = buildCreateSessionParams({ ...args, ultra: true });
    assert.ok(ordinary.ok && ultra.ok);
    assert.equal(ordinary.params.baseline_tier, "med");
    assert.ok(!Object.hasOwn(ordinary.params, "ultra"));
    assert.ok(!Object.hasOwn(ultra.params, "baseline_tier"));
    assert.equal(ultra.params.ultra, true);
  }
});
