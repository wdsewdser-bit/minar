import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();
const { App } = await load("/src/app/App.tsx");

// Controllers and views refer to each other before all of them exist; a wrong order throws here.
test("the page shows its start screen before it has a connection", () => {
  const html = renderToString(() => App());
  assert.ok(!html.includes("The page cannot be shown right now"), "a view failed to render");
  assert.ok(html.includes("Minar"));
  assert.ok(html.includes("What shall we do today?"));
});
