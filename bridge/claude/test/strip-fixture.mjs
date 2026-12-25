// What the tests of the tail strip share. They only use temporary directories, never ~/.claude.

import fs from "node:fs";
import os from "node:os";
import path from "node:path";

/** The self-check of a machine that has everything. */
export const OK_SELFCHECK = async () => ({
  checked_at: Date.now(),
  sdk: { available: true, version: "0.3.325", resume_session_at_supported: true, error: null },
  cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
  rewind_available: true,
  preferred_transport: "sdk",
  can_tail_strip_thinking: true,
  warnings: [],
});

export function makeTempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "hbridge-strip-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

export function writeJsonl(filePath, entries) {
  fs.writeFileSync(filePath, entries.map((e) => JSON.stringify(e)).join("\n") + "\n", "utf8");
}

export function makeTwoTurnTranscript() {
  return [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Turn 1 question" } },
    {
      type: "assistant",
      uuid: "a1-think",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "secret1", signature: "sig1" }] },
    },
    {
      type: "assistant",
      uuid: "a1-text",
      parentUuid: "a1-think",
      message: { id: "m1", role: "assistant", content: [{ type: "text", text: "Answer 1" }] },
    },
    {
      type: "user",
      uuid: "u2",
      parentUuid: "a1-text",
      message: { role: "user", content: [{ type: "text", text: "Turn 2 question" }] },
    },
    {
      type: "assistant",
      uuid: "a2-think",
      parentUuid: "u2",
      message: { id: "m2", role: "assistant", content: [{ type: "thinking", thinking: "secret2", signature: "sig2" }] },
    },
    {
      type: "assistant",
      uuid: "a2-text",
      parentUuid: "a2-think",
      message: { id: "m2", role: "assistant", content: [{ type: "text", text: "Answer 2" }] },
    },
  ];
}
