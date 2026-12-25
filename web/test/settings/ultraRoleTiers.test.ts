import assert from "node:assert/strict";
import { test } from "node:test";
import { TIER_ORDER, ULTRA_ROLES } from "../../src/features/settings/featureMeta.ts";
import { PRESET_FEATURES, setUltraRoleTier } from "../../src/state/features.ts";
import { buildCreateSessionParams } from "../../src/state/selectors.ts";
import type { Tier, TierBindingInfo, UltraDefaultTiers } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();
const { Settings } = await load("/src/features/settings/Settings.tsx");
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
  htmlOf(() =>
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
  );
const marker = 'aria-label="Ultra roles and their default tiers"';
const rolePickers = (html: string) => {
  const rows = html.slice(html.indexOf(marker)).split('class="row"').slice(1);
  assert.equal(rows.length, ULTRA_ROLES.length);
  return ULTRA_ROLES.map(([role, label], n) => {
    assert.ok(rows[n].includes(`aria-label="Default tier: ${label}: `));
    return [role, rows[n]] as const;
  });
};

test("settings: each Ultra picker shows its own tier with that tier's model and default thinking", () => {
  const html = render(defaults);
  assert.ok(html.indexOf('data-tier="xhigh"') >= 0 && html.indexOf(marker) > html.indexOf('data-tier="xhigh"'));
  for (const [role, row] of rolePickers(html)) {
    const tier = defaults[role];
    assert.ok(
      row.includes(
        `demo/model-${tier} · default effort: ${{ high: "High", med: "Low", low: "Off", xhigh: "Max" }[tier]}`,
      ),
    );
    assert.match(row, new RegExp(`aria-haspopup="listbox".*? class="select-v truncate">[^<]*\\(${tier}\\)<`));
  }
});

test("changing each role leaves the others' values and model previews unchanged", () => {
  for (const k of Object.keys(defaults) as Array<keyof UltraDefaultTiers>) {
    const edited = setUltraRoleTier(defaults, k, "xhigh");
    assert.deepEqual(edited, { ...defaults, [k]: "xhigh" });
    for (const [role, row] of rolePickers(render(edited))) {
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
