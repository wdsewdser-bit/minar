import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

// ---- 5. 离线可读 / Offline browsing
test("without a connection the list and the search work and changes are disabled", async () => {
  const { SidebarFrame } = await load("/src/app/AppSidebar.tsx");
  const frame = (signedIn: boolean) =>
    renderToString(() =>
      SidebarFrame({ authSession: () => (signedIn ? {} : null), ready: () => false, children: "会话" }),
    );
  assert.doesNotMatch(frame(true), /<fieldset[^>]*disabled/);
  assert.match(frame(true), /data-offline/);
  assert.match(frame(false), /<fieldset[^>]*disabled/);
});
