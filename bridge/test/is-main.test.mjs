// Every script must also work when it is started through a link, as symlinked installs and macOS /tmp do.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { HANG_MS } from "./child.mjs";

const repo = fileURLToPath(new URL("../../", import.meta.url));

const cases = [
  { script: "bridge/claude/main.mjs", input: '{"id":1,"op":"ping"}\n', status: 0, output: /"pong":true/ },
  {
    script: "bridge/claude/models.mjs",
    env: { HARNESS_CLAUDE_CHANNEL: "interactive_cli" },
    status: 1,
    output: /CLI/,
  },
  {
    script: "bridge/mcp/harness-tools.mjs",
    input: '{"jsonrpc":"2.0","id":1,"method":"no/such/method"}\n',
    status: 0,
    output: /method not found: no\/such\/method/,
  },
  { script: "scripts/codex-persistent.mjs", args: ["--help"], status: 0, output: /codex/i },
  { script: "scripts/bench/eval-launch.mjs", status: 2, output: /Cannot capture benchmark launch/ },
  { script: "scripts/bench/eval-manifest.mjs", status: 1, output: /\S/ },
  { script: "scripts/bench/continuation-eval.mjs", status: 0, output: /"synthetic": true/ },
  { script: "scripts/flight-recorder.mjs", args: ["--help"], status: 0, output: /Usage: .*flight-recorder/ },
  { script: "scripts/release/licenses.mjs", status: 1, output: /missing the file to write/ },
  { script: "scripts/release/notes.mjs", args: ["v0"], status: 1, output: /the tag is v0/ },
  { script: "scripts/release/pack.mjs", status: 1, output: /missing --exe/ },
];

for (const { script, args = [], env, input = "", status, output } of cases) {
  test(`${script} runs through a linked directory`, (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "is-main-"));
    const link = path.join(dir, "linked");
    fs.symlinkSync(repo, link, "junction");
    t.after(() => {
      fs.unlinkSync(link); // first, so that removing the directory cannot reach the repository
      fs.rmSync(dir, { recursive: true });
    });

    const run = spawnSync(process.execPath, [path.join(link, script), ...args], {
      env: { ...process.env, ...env },
      input,
      encoding: "utf8",
      timeout: HANG_MS,
    });

    assert.match(run.stdout + run.stderr, output);
    assert.equal(run.status, status);
  });
}
