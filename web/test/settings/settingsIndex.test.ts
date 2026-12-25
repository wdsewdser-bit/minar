import assert from "node:assert/strict";
import { test } from "node:test";
import { FEATURE_FLAGS_META } from "../../src/features/settings/featureMeta.ts";
import { searchSettings, showsFlag, showsRow } from "../../src/features/settings/settingsIndex.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const labels = (query: string) => searchSettings(query).map((hit) => hit.label);

const { load } = await ssrServer();

const { SETTINGS_SECTIONS } = await load("/src/features/settings/settingsIndex.ts");

test("the search finds sections, single rows and feature flags, sections first", () => {
  assert.deepEqual(labels("  "), []);
  assert.deepEqual(labels("no such setting"), []);
  assert.deepEqual(searchSettings("MCP"), [
    { section: "mcp", label: "Outside MCP servers and reconnecting", sub: "MCP servers" },
  ]);
  assert.deepEqual(labels("compact_2"), ["Tool surface"]);
  assert.deepEqual(labels("keepalive"), [
    "Context limit, limits for new windows, old images and keeping the cache warm",
    "Keep the prompt cache warm",
  ]);
  const flag = FEATURE_FLAGS_META.find((item) => item.key === "enable_browser")!;
  assert.deepEqual(searchSettings("enable_browser"), [
    { section: "advanced", label: flag.name, sub: "Features and context" },
  ]);
  assert.equal(searchSettings("e").length, 8, "the list stays short");
});

test("a query leaves only the rows on the page that it finds", () => {
  const flag = FEATURE_FLAGS_META[0];
  assert.ok(showsRow("", "tool_surface_mode") && showsFlag("", flag));
  assert.ok(showsRow(" RUN_CODE ", "tool_surface_mode"));
  assert.ok(!showsRow("run_code", "image_ttl_turns"));
  assert.ok(showsFlag(flag.key, flag));
  assert.ok(!showsFlag("no such setting", flag));
});

test("the basic sections are presets, models, providers, devices and appearance", () => {
  const ids = (advanced: boolean) =>
    SETTINGS_SECTIONS.filter((section: { advanced?: true }) => !!section.advanced === advanced).map(
      (section: { id: string }) => section.id,
    );
  assert.deepEqual(ids(false), ["features", "tiers", "providers", "devices", "appearance"]);
  assert.deepEqual(ids(true), ["advanced", "decision", "mcp"]);
});

test("the switch for subagents is offered", () => {
  assert.ok(
    FEATURE_FLAGS_META.some((f) => f.key === "enable_subagents"),
    "enable_subagents must be exposed in FEATURE_FLAGS_META",
  );
});
