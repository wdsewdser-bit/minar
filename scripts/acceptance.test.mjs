// What acceptance.ps1 refuses before it changes anything. The folder of the user is a temporary one.
import assert from "node:assert/strict";
import { once } from "node:events";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { describe, test } from "node:test";
import { runScript } from "./test/powershell.mjs";
import { freePort, tempFolder } from "./test/resources.mjs";

/** The folder of the acceptance instance of a user, with one file in it. */
function instance(file, marked) {
  const home = tempFolder("harness acceptance-");
  const root = join(home, ".harness-accept");
  const kept = join(root, file);
  mkdirSync(join(kept, ".."), { recursive: true });
  writeFileSync(kept, "retained");
  if (marked) writeFileSync(join(root, "acceptance-layout-v1"), "Harness acceptance layout v1");
  return { home, kept: () => readFileSync(kept, "utf8") };
}
const start = (home, port) =>
  runScript("acceptance.ps1", ["Start", "-Port", `${port}`, "-Reset"], { env: { USERPROFILE: home } });

describe("acceptance.ps1", { concurrency: true, skip: process.platform !== "win32" }, () => {
  for (const port of [8787, 8788])
    test(`port ${port} is reserved: no folder is made`, async () => {
      const home = tempFolder("harness acceptance-");
      const { status, out } = await start(home, port);
      assert.equal(status, 1, out);
      assert.match(out, /invalid or reserved/);
      assert.equal(existsSync(join(home, ".harness-accept")), false);
    });

  test("what listens on the port goes on, and the data of the instance stays", async (t) => {
    const server = createServer((socket) => socket.end()).listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    const { home, kept } = instance("instance/keep-me", true);
    const { status, out } = await start(home, server.address().port);
    assert.equal(status, 1, out);
    assert.match(out, /is occupied; nothing was stopped/);
    assert.equal(kept(), "retained");
  });

  test("a folder that the script has not made is never reset", async () => {
    const { home, kept } = instance("user-data", false);
    const { status, out } = await start(home, await freePort());
    assert.equal(status, 1, out);
    assert.match(out, /Refusing to use unmarked directory/);
    assert.equal(kept(), "retained");
  });
});
