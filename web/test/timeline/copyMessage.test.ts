import assert from "node:assert/strict";
import { test } from "node:test";
import { copyMessageText } from "../../src/features/timeline/copyMessage.ts";

test("copying a message that is not loaded yet reads its full text first", async () => {
  let deferred = true,
    text = "preview";
  const written: string[] = [];
  const run = (loadOk: boolean, writeOk: boolean) =>
    copyMessageText({
      deferred: () => deferred,
      text: () => text,
      loadFull: async () => {
        if (loadOk) {
          deferred = false;
          text = "full text";
        }
      },
      write: async (t) => {
        written.push(t);
        return writeOk;
      },
    });
  assert.match(await run(false, true), /Not copied: the full text could not be read\. Try again later/);
  assert.deepEqual(written, []);
  assert.match(await run(true, false), /The full text is loaded\. Press “Copy” once more/);
  assert.deepEqual(written, ["full text"]);
  assert.equal(await run(true, true), "Copied to the clipboard");
  deferred = true;
  text = "preview";
  assert.equal(await run(true, true), "The full text is on the clipboard");
  assert.equal(written.at(-1), "full text");
  deferred = false;
  assert.match(await run(true, false), /^Not copied/);
});
