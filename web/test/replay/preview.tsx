import { render } from "solid-js/web";
import { ReplayTimeline } from "./ReplayTimeline.tsx";
import { type ReplayFixture, replaySession } from "./replay.ts";
import "../../src/styles/index.css";

const name = new URLSearchParams(location.search).get("fixture") ?? "";
const root = document.getElementById("root")!;
try {
  if (!/^[a-z0-9][a-z0-9-]*$/.test(name)) throw new Error("缺少有效的夹具名");
  const response = await fetch(`/test/fixtures/replay/${name}.json`);
  if (!response.ok) throw new Error(`夹具读取失败：HTTP ${response.status}`);
  const session = replaySession((await response.json()) as ReplayFixture);
  render(
    () => (
      <main style={{ height: "100%", display: "flex", "flex-direction": "column" }}>
        <header class="topbar">
          <strong>会话回放 · {name}</strong>
        </header>
        <ReplayTimeline session={session} />
      </main>
    ),
    root,
  );
  // Only native details are interactive; no RPC, mutations, downloads or external navigation.
  root.addEventListener("click", (event) => {
    if ((event.target as Element).closest("a")) event.preventDefault();
  });
  document.body.dataset.replayReady = "1";
} catch (err) {
  root.textContent = String(err);
  document.body.dataset.replayError = root.textContent;
}
