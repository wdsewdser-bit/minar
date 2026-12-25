import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { LogTail } from "../log-tail.mjs";

function newFile(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "harness-log-tail-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return path.join(dir, "log.jsonl");
}

test("only what is new is read, and a line only once it is complete", (t) => {
  const file = newFile(t);
  const log = new LogTail(file);
  assert.deepEqual(log.rows(), [], "the file does not exist yet");
  const line = Buffer.from('{"text":"中文"}\n');
  const middleOfCharacter = line.indexOf("中") + 1;
  fs.writeFileSync(file, '{"first":1}\n\n');
  fs.appendFileSync(file, line.subarray(0, middleOfCharacter));
  assert.deepEqual(log.rows(), [{ first: 1 }]);
  assert.equal(log.endsWithinLine, true);
  fs.appendFileSync(file, line.subarray(middleOfCharacter));
  assert.deepEqual(log.rows(), [{ text: "中文" }]);
  assert.equal(log.endsWithinLine, false);
  assert.deepEqual(new LogTail(file, fs.statSync(file).size).rows(), []);
});

test("a log that shrinks or holds something else than JSON ends the turn", (t) => {
  const file = newFile(t);
  fs.writeFileSync(file, '{"first":1}\n');
  const log = new LogTail(file);
  log.rows();
  fs.writeFileSync(file, "{}\n");
  assert.throws(() => log.rows(), { code: "PTY_LOG_LIMIT" });
  fs.writeFileSync(file, "no JSON\n");
  assert.throws(() => new LogTail(file).rows(), { code: "PTY_LOG_INVALID" });
});
