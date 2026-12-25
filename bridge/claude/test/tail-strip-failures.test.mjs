// A strip that fails half way, or while the CLI writes: the transcript on the disk stays whole.

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { stripTailFile } from "../tail-strip/apply.mjs";
import { StripConcurrentWriteError, StripVerificationError } from "../tail-strip/errors.mjs";
import { makeTempDir, makeTwoTurnTranscript, OK_SELFCHECK, writeJsonl } from "./strip-fixture.mjs";

test("tail_strip_verification_failure_auto_restores_from_backup_and_warns", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "corrupt-check.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, "utf8");

  const corruptedFs = {
    ...fs,
    writeFileSync(p, data, enc) {
      if (String(p).includes(".tmp-")) {
        const bad =
          makeTwoTurnTranscript()
            .slice(0, 2)
            .map((e) => JSON.stringify(e))
            .join("\n") + "\n";
        return fs.writeFileSync(p, bad, enc);
      }
      return fs.writeFileSync(p, data, enc);
    },
  };

  const warnings = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    enableThinkingTailStrip: true,
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev);
    },
    selfCheckFn: OK_SELFCHECK,
    fsOps: corruptedFs,
  });
  await session.initialize();

  await assert.rejects(
    () => session.stripTail(),
    (err) => err instanceof StripVerificationError && err.details.restored === true,
  );
  assert.equal(fs.readFileSync(file, "utf8"), originalRaw);
  assert.ok(warnings.some((w) => w.data.code === "TAIL_STRIP_VERIFICATION_FAILED_RESTORED"));
  await session.stop();
});

test("tail_strip_mid_write_failure_keeps_original_intact_and_cleans_temp", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "midwrite.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, "utf8");

  const failingFs = {
    ...fs,
    writeFileSync(p, data, enc) {
      if (String(p).includes(".tmp-")) {
        fs.writeFileSync(p, '{"partial":', enc);
        throw new Error("Simulated ENOSPC mid-write");
      }
      return fs.writeFileSync(p, data, enc);
    },
  };

  assert.throws(() => stripTailFile(file, { fsOps: failingFs }), /Simulated ENOSPC mid-write/);
  assert.equal(fs.readFileSync(file, "utf8"), originalRaw);
  assert.deepEqual(
    fs.readdirSync(dir).filter((f) => f.includes(".tmp-")),
    [],
  );
});

test("tail_strip_aborts_rename_on_concurrent_modification", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "concurrent.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const appendedLine =
    JSON.stringify({
      type: "user",
      uuid: "u3-new",
      parentUuid: "a2-text",
      message: { role: "user", content: "concurrent write!" },
    }) + "\n";

  assert.throws(
    () =>
      stripTailFile(file, {
        beforeRenameHook: () => {
          // The CLI adds a line before the rename.
          fs.appendFileSync(file, appendedLine, "utf8");
        },
      }),
    (err) => err instanceof StripConcurrentWriteError && err.code === "CONCURRENT_TRANSCRIPT_MODIFICATION",
  );

  // The line is still there, and the temporary file is gone.
  const afterRaw = fs.readFileSync(file, "utf8");
  assert.ok(afterRaw.includes("u3-new"));
  assert.deepEqual(
    fs.readdirSync(dir).filter((f) => f.includes(".tmp-")),
    [],
  );
});

test("tail_strip_concurrent_append_during_verify_skips_restore_and_preserves_backup", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "verify-append.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const appended =
    JSON.stringify({
      type: "user",
      uuid: "u-appended",
      parentUuid: "a2-text",
      message: { role: "user", content: "new msg" },
    }) + "\n";

  const warnings = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    enableThinkingTailStrip: true,
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev);
    },
    selfCheckFn: OK_SELFCHECK,
    stripTailFn: (transcript, options) =>
      stripTailFile(transcript, {
        ...options,
        verifyHook: () => {
          // Another process adds a message after the rename, and the verification fails.
          fs.appendFileSync(file, appended, "utf8");
          throw new Error("Injected verify failure after concurrent append");
        },
      }),
  });
  await session.initialize();

  let caughtErr;
  try {
    await session.stripTail();
  } catch (err) {
    caughtErr = err;
  }

  assert.ok(caughtErr instanceof StripVerificationError);
  assert.equal(caughtErr.details.restored, false);
  assert.equal(caughtErr.details.skippedRestoreDueToConcurrentAppend, true);
  assert.ok(fs.existsSync(caughtErr.details.backupPath));
  // The old copy must not replace what another program added.
  assert.ok(fs.readFileSync(file, "utf8").includes("u-appended"));
  assert.ok(warnings.some((w) => w.data.code === "TAIL_STRIP_RESTORE_SKIPPED_CONCURRENT_APPEND"));
  await session.stop();
});

test("tail_strip_write_error_with_concurrent_append_preserves_disk_and_backup", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "rename-err-append.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const appended =
    JSON.stringify({
      type: "user",
      uuid: "u-race",
      parentUuid: "a2-text",
      message: { role: "user", content: "race" },
    }) + "\n";

  const raceFs = {
    ...fs,
    renameSync(src, dst) {
      if (String(src).includes(".tmp-")) {
        fs.appendFileSync(dst, appended, "utf8");
        throw new Error("Simulated rename failure during concurrent append");
      }
      return fs.renameSync(src, dst);
    },
  };

  assert.throws(
    () => stripTailFile(file, { fsOps: raceFs }),
    (err) => err instanceof StripConcurrentWriteError && err.details.skippedRestoreDueToConcurrentAppend === true,
  );
  assert.ok(fs.readFileSync(file, "utf8").includes("u-race"));
  assert.ok(
    fs.existsSync(
      fs
        .readdirSync(dir)
        .map((f) => path.join(dir, f))
        .find((f) => f.includes(".bak-")),
    ),
  );
});
