// Rewrites the transcript of the CLI behind a finished batch of tool calls. The CLI has stopped there, and goes on with
// what the file says then.

import fs from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { replaceFile } from "./tail-strip/files.mjs";
import { withStripLock } from "./tail-strip/lock.mjs";
import { waitForToolResults } from "./transcript.mjs";

/** The CLI writes its last lines while it ends, and nobody waits for that. */
const ATTEMPTS = 3;
/** One of them says that a hook has stopped it. The model would read that before its next request, and wonder about it. */
const STOP_NOTE = "hook_stopped_continuation";
const STOP_NOTE_MS = 1_000;

class TranscriptChanged extends Error {}

/** `change` gets the lines of the file and returns the new ones, or null to leave them as they are. */
export async function rewriteAfterBatch({ file, ids, kind, timeoutMs, beforeRename }, change) {
  if (!(await waitForToolResults(file, ids, timeoutMs)))
    throw new Error("The transcript does not have the results of the batch");
  const noteBy = Date.now() + Math.min(timeoutMs, STOP_NOTE_MS);
  for (let attempt = 1; ; ) {
    try {
      const noteMayCome = Date.now() < noteBy;
      if (withStripLock(file, fs, () => rewrite(file, { ids, kind, beforeRename, noteMayCome }, change))) return;
    } catch (error) {
      if (!(error instanceof TranscriptChanged) || attempt++ === ATTEMPTS) throw error;
    }
    await sleep(50);
  }
}

/** Returns false when it is too early. */
function rewrite(file, { ids, kind, beforeRename, noteMayCome }, change) {
  const before = fs.statSync(file);
  const lines = fs.readFileSync(file, "utf8").split("\n");
  const note = stopNote(lines, ids);
  if (!note && noteMayCome) return false;
  const changed = change(lines);
  if (!changed && !note) return true;
  const result = note ? silenced(changed ?? lines, note) : changed;
  replaceFile(file, result.join("\n"), {
    fsOps: fs,
    kind,
    beforeRename: () => {
      beforeRename?.();
      const now = fs.statSync(file);
      if (now.mtimeMs !== before.mtimeMs || now.size !== before.size)
        throw new TranscriptChanged("The transcript changed while it was rewritten");
    },
  });
  return true;
}

/** The note behind the results of the batch. The model has already read the earlier ones. */
function stopNote(lines, ids) {
  for (const line of lines.toReversed()) {
    if (line.includes(STOP_NOTE)) {
      const row = JSON.parse(line);
      if (row.attachment?.type === STOP_NOTE) return row;
    }
    if (line.includes('"tool_result"') && ids.some((id) => line.includes(id))) return null;
  }
  return null;
}

/**
 * An answer that the CLI shows but never sends takes the place of the note. Behind bare results the CLI would answer for
 * the model, "No response requested.", and a model that has read this a dozen times ends its turn with the same words.
 */
function silenced(lines, { uuid }) {
  const at = lines.findIndex((line) => line.includes(uuid) && JSON.parse(line).uuid === uuid);
  const { attachment, rendered, renderedRole, ...row } = JSON.parse(lines[at]);
  const content = [{ type: "text", text: "[harness] The turn goes on." }];
  const usage = { input_tokens: 0, output_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 };
  const message = { id: uuid, type: "message", role: "assistant", model: "<synthetic>", content, usage };
  return lines.with(at, JSON.stringify({ ...row, type: "assistant", isVirtual: true, message }));
}
