// hot-dev.ps1 on temporary folders: nothing is built, and no running service is touched.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { lstatSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import { describe, test } from "node:test";
import { functionsOf, headCommit, powerShellOutput, quote, runPowerShell, runScript } from "./test/powershell.mjs";
import { freePort, tempFolder } from "./test/resources.mjs";

const prefix = "minar hot dev-";

describe("hot-dev.ps1", { concurrency: true, skip: process.platform !== "win32" }, () => {
  test("a dry run prints the plan; no folder is made", async () => {
    const root = tempFolder(prefix);
    const folders = { "-HarnessHome": "home", "-ReleaseRoot": "releases", "-TargetDir": "target" };
    const args = Object.entries(folders).flatMap(([name, folder]) => [name, path.join(root, folder)]);
    const result = await runScript("hot-dev.ps1", ["-Port", `${await freePort()}`, ...args, "-DryRun"]);
    assert.equal(result.status, 0, result.out);
    assert.match(result.out, /DRY RUN HOT-DEV:/);
    const stamp = result.out.match(/Stamp=([0-9a-f]{8})-dev-\d{8}T\d{6} /);
    assert.equal(stamp?.[1], headCommit().slice(0, 8));
    assert.match(result.out, /cargo build --profile hot -p harness-cli/);
    assert.match(result.out, /HARNESS_BUILD_COMMIT_OVERRIDE=[0-9a-f]{8}-dev-\d{8}T\d{6}\)/);
    assert.match(result.out, /junctions: bridge, runners, scripts, web\/dist/);
    assert.match(result.out, /RequireClaudeReady=False/);
    assert.deepEqual(readdirSync(root), []);
  });

  test("a staged release links to the working tree, and deleting one leaves the tree alone", async () => {
    const root = tempFolder(prefix);
    const tree = path.join(root, "repo");
    const sources = {
      "bridge/claude/main.mjs": "bridge",
      "runners/run-code/runner.mjs": "runner",
      "scripts/codex-persistent.mjs": "script",
      "sidecars/agy-gateway/main.mjs": "sidecar",
      "web/dist/index.html": "page",
    };
    const contents = (folder) =>
      Object.fromEntries(Object.keys(sources).map((file) => [file, readFileSync(path.join(folder, file), "utf8")]));
    for (const [file, content] of Object.entries(sources)) {
      mkdirSync(path.dirname(path.join(tree, file)), { recursive: true });
      writeFileSync(path.join(tree, file), content);
    }
    const exe = path.join(root, "harness.exe");
    writeFileSync(exe, "program");
    const releases = path.join(root, "releases", "dev");
    const [serving, old, latest] = [1, 2, 3].map((second) => `aaaaaaaa-dev-20261219T10000${second}`);
    const commit = "a".repeat(40);
    const stage = (stamp) =>
      `$null = New-SlimDevStage ${[tree, exe, path.join(releases, stamp), commit, stamp].map(quote).join(" ")} 7`;
    const names = ["Log", "Remove-JunctionSafe", "Link-DirOrCopy", "New-SlimDevStage", "Remove-OldDevReleases"];
    await powerShellOutput(`${functionsOf("hot-dev.ps1", names)}
      $Utf8 = [Text.UTF8Encoding]::new($false)
      ${[serving, old, latest].map(stage).join("\n")}
      Remove-OldDevReleases ${quote(releases)} @(${quote(path.join(releases, serving))}) 1`);

    assert.deepEqual(readdirSync(releases), [serving, latest], "the newest one and the one in use stay");
    assert.deepEqual(contents(tree), sources);
    const release = path.join(releases, latest);
    assert.deepEqual(contents(release), sources);
    for (const folder of ["bridge", "runners", "scripts", "sidecars", "web/dist"])
      assert.equal(lstatSync(path.join(release, folder)).isSymbolicLink(), true, folder);
    assert.equal(readFileSync(path.join(release, "harness.exe"), "utf8"), "program");
    // The keeper reads this file before it switches.
    const { built_at, ...manifest } = JSON.parse(readFileSync(path.join(release, "deploy-release.json"), "utf8"));
    assert.deepEqual(manifest, { commit, dev_stamp: latest, release, hot_protocol: 7, dev_build: true });
  });

  test("the smoke check wants the expected build and an answer of the RPC", async (t) => {
    const home = tempFolder(prefix);
    writeFileSync(path.join(home, "auth.key"), "the key\n");
    const stamp = "12345678-dev-20261219T120000";
    const server = createServer((request, response) => {
      response.statusCode = request.url === "/healthz" ? 200 : 404;
      response.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: stamp }));
    });
    // As much of a WebSocket as the check needs: the handshake, one answer and the end.
    const sockets = [];
    server.on("upgrade", ({ url, headers }, socket) => {
      sockets.push([url, headers.authorization]);
      const accept = createHash("sha1").update(`${headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`);
      const answer = JSON.stringify({ jsonrpc: "2.0", id: "1", result: { protocol: { major: 1, minor: 0 } } });
      socket.write(
        [
          "HTTP/1.1 101 Switching Protocols",
          "Upgrade: websocket",
          "Connection: Upgrade",
          `Sec-WebSocket-Accept: ${accept.digest("base64")}`,
          "Sec-WebSocket-Protocol: harness.rpc.v1",
          "\r\n",
        ].join("\r\n"),
      );
      socket.once("data", () => {
        socket.write(Buffer.concat([Buffer.from([0x81, answer.length]), Buffer.from(answer)]));
        socket.once("data", () => socket.end(Buffer.from([0x88, 0])));
      });
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    const check = (expected) =>
      runPowerShell(`${functionsOf("hot-dev.ps1", ["Invoke-DevLightSmoke"])}
        Invoke-DevLightSmoke ${server.address().port} ${quote(home)} ${quote(expected)}`);
    const [right, wrong] = await Promise.all([check(stamp), check("00000000-dev-20261219T000000")]);
    assert.equal(right.status, 0, right.out);
    assert.match(right.out, /Dev smoke OK:/);
    assert.notEqual(wrong.status, 0, wrong.out);
    assert.match(wrong.out, /backend_commit mismatch/);
    assert.deepEqual(sockets, [["/rpc", "Bearer the key"]]);
  });
});
