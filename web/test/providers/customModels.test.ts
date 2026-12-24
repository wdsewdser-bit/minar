import assert from "node:assert/strict";
import test from "node:test";
import {
  addCustomModel,
  customDraftFields,
  isValidModelId,
  parseExtraBody,
  parseModelExtraBody,
  providerPayload,
  validateProviderDraft,
} from "../../src/features/providers/providerDraft.ts";

const base = {
  id: "or",
  url: "https://openrouter.ai/api/v1",
  keyEnv: "",
  keyMode: "direct" as const,
  key: "k",
  kind: "chat_completions",
};

test("model ids allow @ / : . and reject whitespace, control chars and over-long ids", () => {
  for (const ok of ["@preset/dsk", "deepseek/deepseek-v4:floor", "a.b-c_d", "x".repeat(200)])
    assert.equal(isValidModelId(ok), true, ok);
  for (const bad of ["", "a b", "a\tb", "a\u0000b", "x".repeat(201)]) assert.equal(isValidModelId(bad), false);
});

test("addCustomModel trims, de-duplicates and reports errors", () => {
  const a = addCustomModel([], "  @preset/dsk ");
  assert.deepEqual(a.list, ["@preset/dsk"]);
  assert.ok(addCustomModel(a.list, "@preset/dsk").error);
  assert.ok(addCustomModel(a.list, "bad id").error);
});

test("channel JSON must be an object without protected keys", () => {
  assert.deepEqual(parseExtraBody("  "), { ok: true, value: undefined });
  assert.deepEqual(parseExtraBody('{"provider":{"order":["fireworks"]},"service_tier":"flex"}'), {
    ok: true,
    value: { provider: { order: ["fireworks"] }, service_tier: "flex" },
  });
  for (const bad of ["{", "[1]", "3", '{"tools":[]}', '{"stream":false}'])
    assert.equal(parseExtraBody(bad).ok, false, bad);
});

test("per-model JSON maps model ids to objects", () => {
  assert.equal(parseModelExtraBody('{"@preset/dsk":{"service_tier":"flex"}}').ok, true);
  for (const bad of ['{"m":1}', '{"m":{"messages":[]}}', '{"a b":{}}', "[]", "{"])
    assert.equal(parseModelExtraBody(bad).ok, false, bad);
});

test("payload carries custom fields; invalid JSON blocks save; empty fields are omitted", () => {
  const p = providerPayload(
    {
      ...base,
      customModels: ["@preset/dsk"],
      extraBodyText: '{"service_tier":"flex"}',
      modelExtraText: '{"@preset/dsk":{"temperature":0.2}}',
    },
    ["api-a"],
  );
  assert.deepEqual(p.custom_models, ["@preset/dsk"]);
  assert.deepEqual((p as any).extra_body, { service_tier: "flex" });
  assert.deepEqual((p as any).model_extra_body, { "@preset/dsk": { temperature: 0.2 } });
  const plain = providerPayload(base, []) as any;
  assert.equal("extra_body" in plain, false);
  assert.equal(validateProviderDraft({ ...base, extraBodyText: "{oops" }), "自定义请求参数不是有效的 JSON");
  assert.equal(validateProviderDraft({ ...base, extraBodyText: '{"a":1}' }), null);
});

test("discovery switch: default on, off drops discovered models and needs a manual id", () => {
  assert.equal(customDraftFields({}).discoverModels, true);
  assert.equal(customDraftFields({ discover_models: false }).discoverModels, false);
  const on = providerPayload({ ...base, customModels: ["m"] }, ["api-a"]) as any;
  assert.equal("discover_models" in on, false);
  assert.deepEqual(on.models, ["api-a"]);
  const off = providerPayload({ ...base, discoverModels: false, customModels: ["m"] }, ["api-a"]) as any;
  assert.equal(off.discover_models, false);
  assert.deepEqual(off.models, []);
  assert.match(validateProviderDraft({ ...base, discoverModels: false, customModels: [] }) ?? "", /手动添加/);
  assert.equal(validateProviderDraft({ ...base, discoverModels: false, customModels: ["m"] }), null);
});

test("customDraftFields round-trips backend state", () => {
  const f = customDraftFields({ custom_models: ["m"], extra_body: { a: 1 }, model_extra_body: {} });
  assert.deepEqual(f.customModels, ["m"]);
  assert.deepEqual(JSON.parse(f.extraBodyText), { a: 1 });
  assert.equal(f.modelExtraText, "");
});
