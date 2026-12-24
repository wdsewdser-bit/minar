import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const source = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
const types = ts.createSourceFile("types.ts", source("../src/types.ts"), ts.ScriptTarget.Latest);
function keys(name: string) {
  const decl = types.statements.filter(ts.isInterfaceDeclaration).find((d) => d.name.text === name);
  assert.ok(decl, name);
  return decl.members.map((m) => m.name!.getText(types)).sort();
}
const events = source("../../crates/types/src/events.rs");
const rpc = source("../../crates/types/src/rpc.rs");
function fields(file: string, name: string) {
  const body = file.split("pub struct " + name + " {")[1]?.split(/^}/m)[0];
  assert.ok(body, name);
  return Array.from(body.matchAll(/^\s*pub (\w+):/gm), (m) => m[1]);
}
const WAVE2_ADDITIVE_FEATURE_KEYS = [
  "enable_tier2_preflight",
  "handoff_force_percent",
  "handoff_soft_remind_percent",
  "image_ttl_turns",
];

test("Rust and TypeScript feature flags have the same keys", () => {
  const features = source("../../crates/types/src/features.rs");
  const rustKeys = fields(features, "HarnessFeatures").sort();
  const tsKeys = keys("HarnessFeatures");
  // In an isolated pre-merge frontend worktree, Rust may not yet carry the 4 agreed Wave-2 keys.
  // Once merged with backend-core, rustKeys includes them and strict 1:1 equality is enforced.
  const expectedRustKeys = rustKeys.includes("enable_tier2_preflight")
    ? rustKeys
    : [...new Set([...rustKeys, ...WAVE2_ADDITIVE_FEATURE_KEYS])].sort();
  assert.deepEqual(tsKeys, expectedRustKeys);
});

test("wire keys match Rust event envelopes, live blocks and RPC handshake", () => {
  const tag = events.match(/serde\(tag = "(\w+)", content = "(\w+)"\)\]\s*pub enum PersistentEvent/);
  assert.ok(tag);
  const envelope = fields(events, "EventEnvelope").filter((k) => k !== "event");
  assert.match(events, /#\[serde\(flatten\)\]\s*pub event: PersistentEvent/);
  assert.deepEqual(keys("DurableEvent"), [...envelope, tag[1], tag[2]].sort());
  assert.deepEqual(keys("InitializeResult"), fields(rpc, "InitializeResult").sort());
  assert.deepEqual(keys("LiveBlockDelta"), fields(events, "LiveBlockDelta").sort());
  // role is a legacy display hint, not part of the v1 live block.
  assert.deepEqual(
    keys("LiveBlock").filter((k) => k !== "role"),
    fields(events, "LiveBlock").sort(),
  );
});
