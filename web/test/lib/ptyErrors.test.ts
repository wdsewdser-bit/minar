import assert from "node:assert/strict";
import test from "node:test";
import { explainError } from "../../src/lib/errors.ts";

test("interactive CLI errors keep their actionable reason instead of the network hint", () => {
  const untrusted = explainError(
    "transport error: [PTY_WORKSPACE_UNTRUSTED] Claude CLI has not trusted this workspace. 需要信任的目录 / Directory: D:\\work",
  );
  assert.match(
    untrusted,
    /The interactive CLI does not trust this directory yet \(D:\\work\)\. Open PowerShell there, run \$env:CLAUDE_CONFIG_DIR = Join-Path \$env:USERPROFILE "\.harness\/claude-cli"; claude, confirm yourself that you trust it, then try again/,
  );
  assert.doesNotMatch(
    untrusted,
    /The connection was lost or took too long\. Check the network and the provider, then try again/,
  );
  assert.match(
    explainError("transport error: [PTY_TURN_TIMEOUT] Claude CLI did not report a completed turn"),
    /Interactive Claude CLI: .*completed turn/,
  );
});
