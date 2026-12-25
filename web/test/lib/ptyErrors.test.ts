import assert from "node:assert/strict";
import test from "node:test";
import { explainError } from "../../src/lib/errors.ts";

test("interactive CLI errors keep their actionable reason instead of the network hint", () => {
  const untrusted = explainError(
    "transport error: [PTY_WORKSPACE_UNTRUSTED] Claude CLI has not trusted this workspace. 需要信任的目录 / Directory: D:\\work",
  );
  assert.match(untrusted, /尚未信任此目录（D:\\work）/);
  assert.doesNotMatch(untrusted, /连接中断/);
  assert.match(
    explainError("transport error: [PTY_TURN_TIMEOUT] Claude CLI did not report a completed turn"),
    /交互式 Claude CLI：.*completed turn/,
  );
});
