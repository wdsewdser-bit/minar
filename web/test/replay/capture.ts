// Pictures of recorded sessions, for a look by eye: node web/test/replay/capture.ts --all | <fixture> [<fixture> ...]
import { mkdir, readdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { closeBrowser, inBrowser, until } from "../helpers/browser.ts";

const from = (path: string) => fileURLToPath(new URL(path, import.meta.url));
const output = from("../../../review/ui-audit/replay/");
const fixtures = (await readdir(from("../fixtures/replay")))
  .filter((file) => file.endsWith(".json"))
  .map((file) => file.slice(0, -5))
  .sort();
const args = process.argv.slice(2);
const names = args[0] === "--all" ? fixtures : args;
if (!names.length || names.some((name) => !fixtures.includes(name))) {
  console.error("Usage: node web/test/replay/capture.ts --all | <fixture> [<fixture> ...]");
  console.error("Fixtures:", fixtures.join(", "));
  process.exit(2);
}

/** The part a picture starts with, and the folds it shows open. */
const focus: Record<string, string[]> = {
  attachments: [".message-attachments"],
  "bash-failure": [".tool-card.is-failed"],
  "prefetch-local": [".prefetch-card"],
  "prefetch-subagent": [".subagent-card", ".prefetch-card"],
  "read-rpc": [".flow-tool .tool-card", ".prefetch-card"],
};

const skip = (reason?: string) => {
  throw new Error(reason);
};
try {
  for (const name of names)
    await inBrowser({ skip }, `test/replay/index.html?fixture=${name}`, async (evaluate, _keyboard, tab) => {
      const dir = join(output, name);
      await mkdir(dir, { recursive: true });
      for (const [width, height] of [
        [1440, 900],
        [375, 812],
      ]) {
        await tab.resize(width, height);
        await tab.reload();
        const problem = await until(
          () => evaluate("document.body.dataset.replayReady ? 'none' : document.body.dataset.replayError"),
          name,
        );
        if (problem !== "none") throw new Error(`${name}: ${problem}`);
        await evaluate(`(async () => {
          const nodes = ${JSON.stringify(focus[name] ?? [".tool-card", ".msg-user"])}.map((s) => document.querySelector(s));
          for (const node of nodes) if (node?.matches("details")) node.open = true;
          await document.fonts.ready;
          await Promise.all([...document.images].map((image) => {
            image.loading = "eager";
            return image.decode().catch(() => {});
          }));
          nodes[0].scrollIntoView({ block: "start" });
          await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done)));
        })()`);
        await writeFile(join(dir, `${width}x${height}.png`), await tab.screenshot());
        console.log(`${name}/${width}x${height}.png`);
      }
    });
} finally {
  await closeBrowser();
}
