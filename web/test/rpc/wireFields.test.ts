import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";
import { stateLabel } from "../../src/lib/labels.ts";
import { PRESET_FEATURES } from "../../src/state/features.ts";

const source = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
const types = ts.createSourceFile("types.ts", source("../../src/types.ts"), ts.ScriptTarget.Latest);
function keys(name: string) {
  const decl = types.statements.filter(ts.isInterfaceDeclaration).find((d) => d.name.text === name);
  assert.ok(decl, name);
  return decl.members.map((m) => m.name!.getText(types)).sort();
}
const events = source("../../../crates/types/src/events.rs");
const live = source("../../../crates/types/src/live.rs");
const features = source("../../../crates/types/src/features.rs");
const replay = source("../../../crates/server-export/src/replay/rows.rs");
function fields(file: string, name: string) {
  const body = file.split("pub struct " + name + " {")[1]?.split(/^}/m)[0];
  assert.ok(body, name);
  return Array.from(body.matchAll(/^\s*pub (\w+):/gm), (m) => m[1]);
}

test("Rust and TypeScript feature flags have the same keys", () => {
  assert.deepEqual(keys("HarnessFeatures"), fields(features, "HarnessFeatures").sort());
});

/** The value of a field in a Rust preset, written as the JSON that the server sends. */
function jsonValue(rust: string): unknown {
  if (rust === "true" || rust === "false") return rust === "true";
  if (rust === "None") return null;
  if (rust === "BTreeMap::new()") return {};
  const constant = features.match(new RegExp(`const ${rust}: \\w+ = (\\d+);`));
  if (constant) return Number(constant[1]);
  const list = rust.match(/^(\w+)\(\)$/)?.[1];
  if (list) {
    const body = features.split(`fn ${list}() -> BTreeSet<String> {`)[1]?.split(/^}/m)[0];
    assert.ok(body, rust);
    return Array.from(body.matchAll(/"([^"]+)"/g), (m) => m[1]);
  }
  // An enum: AntiSlumpMode::Subagent is "subagent", ToolSurfaceMode::Compact2 is "compact_2".
  const variant = rust.match(/^\w+::(\w+)$/)?.[1];
  assert.ok(variant, rust);
  return variant.replace(/(?<=[a-z])(?=[A-Z0-9])/g, "_").toLowerCase();
}

for (const [name, preset] of Object.entries(PRESET_FEATURES)) {
  test(`the page and the server mean the same settings by the preset ${name}`, () => {
    const body = features.split(`pub fn ${name}() -> Self {`)[1]?.split(/^ {4}}/m)[0];
    assert.ok(body, name);
    const values = Array.from(body.matchAll(/^ +(\w+): ([\w:]+(?:\(\))?),$/gm), (m) => [m[1], jsonValue(m[2])]);
    assert.deepEqual(preset, Object.fromEntries(values));
  });
}

test("every state of a job and of a daemon has a name", () => {
  const jobs = source("../../../crates/tools/src/jobs/record.rs")
    .split("impl JobState {")[1]
    ?.split(/^}/m)[0]
    .matchAll(/Self::\w+ => "(\w+)"/g);
  const daemons = events
    .split("pub enum DaemonState {")[1]
    ?.split(/^}/m)[0]
    .matchAll(/^ +(\w+),$/gm);
  assert.ok(jobs && daemons);
  const states = [...Array.from(jobs, (m) => m[1]), ...Array.from(daemons, (m) => m[1].toLowerCase())];
  assert.ok(states.includes("timed_out") && states.includes("stopped"), states.join());
  assert.deepEqual(
    states.filter((state) => stateLabel(state) === state),
    [],
  );
});

test("events and live blocks have the keys that the server sends", () => {
  // The replay query builds every event a client receives.
  const event = replay.match(/json_object\(('event_id',.*?)\) END/s)?.[1];
  assert.ok(event, "the event of the replay query");
  assert.deepEqual(keys("DurableEvent"), Array.from(event.matchAll(/'(\w+)',/g), (m) => m[1]).sort());
  assert.deepEqual(keys("LiveBlockDelta"), fields(live, "LiveBlockDelta").sort());
  // role is a legacy display hint, not part of the v1 live block.
  assert.deepEqual(
    keys("LiveBlock").filter((k) => k !== "role"),
    fields(live, "LiveBlock").sort(),
  );
});
