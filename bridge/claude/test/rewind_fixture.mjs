import fs from "node:fs";
import os from "node:os";
import path from "node:path";

// Stream-json mock SDKs do not write a native transcript; supply their on-disk rows separately.
export function writeRewindFixture(t, sessionId, events) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bridge-rewind-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, sessionId + ".jsonl");
  const rows = events.map((event) =>
    typeof event === "string"
      ? { type: "assistant", uuid: event, message: { content: [{ type: "text", text: "fixture" }] } }
      : event,
  );
  fs.writeFileSync(file, rows.map((row) => JSON.stringify({ ...row, sessionId })).join("\n") + "\n");
  return file;
}
