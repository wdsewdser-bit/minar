import assert from "node:assert/strict";
import { createServer as createHttpServer } from "node:http";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { loadConfigFromFile } from "vite";
import { createSettingsDraft } from "../src/settingsDraft.ts";
import { createServer } from "./viteServer.ts";

test("saving a settings snapshot advances the baseline without losing newer edits", async () => {
  let resolve!: (value: { threshold: number }) => void;
  const draft = createSettingsDraft({
    key: "quota",
    label: "quota",
    canSave: () => true,
    load: async () => ({ threshold: 90 }),
    persist: (submitted) =>
      new Promise((done) => {
        assert.equal(submitted.threshold, 55);
        resolve = done;
      }),
  });
  await draft.load();
  draft.edit({ threshold: 55 });
  const pending = draft.saveItem()!.run();
  await draft.load(); // A section remount must not reload over the draft.
  draft.edit({ threshold: 40 });
  resolve({ threshold: 55 });
  await pending;
  assert.equal(draft.draft()?.threshold, 40);
  assert.equal(draft.dirty(), true);
  draft.discard();
  assert.equal(draft.draft()?.threshold, 55);
  assert.equal(draft.dirty(), false);
});

test("Vite proxies interrupt and attachment uploads without changing the method, path or body", async () => {
  const config = await loadConfigFromFile(
    { command: "serve", mode: "development" },
    fileURLToPath(new URL("../vite.config.ts", import.meta.url)),
  );
  const api = config?.config.server?.proxy?.["/api"];
  assert.ok(api && typeof api !== "string");
  assert.equal(api.target, "http://127.0.0.1:8787");
  const upstream = createHttpServer(async (req, res) => {
    const data: Buffer[] = [];
    for await (const chunk of req) data.push(chunk);
    res.end(JSON.stringify([req.method, req.url, Buffer.concat(data).toString()]));
  });
  await new Promise<void>((resolve) => upstream.listen(0, "127.0.0.1", resolve));
  const addr = upstream.address();
  assert.ok(addr && typeof addr === "object");
  try {
    const vite = await createServer({
      configFile: false,
      logLevel: "silent",
      optimizeDeps: { noDiscovery: true },
      server: {
        host: "127.0.0.1",
        port: 0,
        ws: false,
        watch: null,
        proxy: { "/api": { ...api, target: "http://127.0.0.1:" + addr.port } },
      },
    });
    try {
      await vite.listen();
      const local = vite.httpServer!.address();
      assert.ok(local && typeof local === "object");
      for (const [path, body] of [
        ["/api/turn/interrupt", '{"session_id":"s"}'],
        ["/api/sessions/s/attachments/upload/a.txt", "attachment bytes"],
      ]) {
        const response = await fetch("http://127.0.0.1:" + local.port + path, { method: "POST", body });
        assert.equal(response.status, 200);
        assert.deepEqual(await response.json(), ["POST", path, body]);
      }
    } finally {
      await vite.close();
    }
  } finally {
    await new Promise<void>((resolve, reject) => upstream.close((e) => (e ? reject(e) : resolve())));
  }
});
