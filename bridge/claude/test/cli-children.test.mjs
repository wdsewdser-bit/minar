// What the Claude CLI started ends with it.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { HANG_MS } from "../../test/child.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

const alive = (pid) => {
  try {
    return process.kill(pid, 0);
  } catch {
    return false;
  }
};

async function waitUntil(check) {
  for (const end = Date.now() + HANG_MS; !check(); await delay(20)) {
    if (Date.now() > end) throw new Error("Timed out: " + check);
  }
}

test("a stopped CLI leaves none of its processes behind", {
  skip: process.platform === "win32" && "taskkill /T ends the tree there",
}, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "minar-cli-children-"));
  const pidFile = path.join(dir, "pid");
  // Like a command of the CLI: in a group of its own, with a process below it, and a polite signal does not end it.
  const command = 'trap \'\' TERM; sh -c \'trap "" TERM; echo $$ > "$0"; sleep 300; :\' "$0"; :';
  const cli = `require("node:child_process").spawn("sh", ["-c", ${JSON.stringify(command)}, ${JSON.stringify(pidFile)}], { detached: true, stdio: "ignore" }); setInterval(() => {}, 1000);`;
  t.after(() => {
    try {
      process.kill(Number(fs.readFileSync(pidFile, "utf8")), "SIGKILL");
    } catch {
      /* ended, as it should be */
    }
    fs.rmSync(dir, { recursive: true });
  });
  const session = new ClaudeBridgeSession({
    selfCheckFn: async () => ({ preferred_transport: "cli", sdk: {}, cli: {}, warnings: [] }),
    cliSpawn: () => spawn(process.execPath, ["-e", cli]),
  });
  await session.initialize();
  const turn = await session.sendTurn({ prompt: "hold" });
  await waitUntil(() => fs.existsSync(pidFile) && fs.readFileSync(pidFile, "utf8").trim());
  const pid = Number(fs.readFileSync(pidFile, "utf8"));
  assert.ok(alive(pid));

  await session.stop();
  await turn.completion;

  await waitUntil(() => !alive(pid));
});
