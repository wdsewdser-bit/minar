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
  assert.match(await run(false, true), /没有读到/);
  assert.deepEqual(written, []);
  assert.match(await run(true, false), /再点一次/);
  assert.deepEqual(written, ["full text"]);
  assert.equal(await run(true, true), "已复制到剪贴板");
  deferred = true;
  text = "preview";
  assert.equal(await run(true, true), "已复制完整正文到剪贴板");
  assert.equal(written.at(-1), "full text");
  deferred = false;
  assert.match(await run(true, false), /^复制失败/);
});
