// Puts pictures of the programs that the model just wrote into the transcript of the CLI, before its next request reads
// them. Only that batch is changed, which no cache holds yet.

import fs from "node:fs";
import { replaceFile } from "./tail-strip/files.mjs";
import { withStripLock } from "./tail-strip/lock.mjs";
import { waitForToolResults } from "./transcript.mjs";

export const PROGRAM_TOOL = "mcp__harness__run_code";

/**
 * Changes the calls of `programs` (id to blocks of pictures) that succeeded, and returns how many. The other lines keep
 * every byte. `note` takes the place of a program; `rules` for reading the pictures go to the first one.
 */
export async function showPrograms({ file, ids, programs, note, rules, timeoutMs, beforeRename }) {
  if (!(await waitForToolResults(file, ids, timeoutMs)))
    throw new Error("The transcript does not have the results of the batch");
  return withStripLock(file, fs, () => {
    const before = fs.statSync(file);
    const lines = fs.readFileSync(file, "utf8").split("\n");
    const rows = new Map(); // line number to the parsed line of one of these calls
    for (const [i, line] of lines.entries()) {
      if (![...programs.keys()].some((id) => line.includes(id))) continue;
      const row = JSON.parse(line);
      if (row.isSidechain !== true && Array.isArray(row.message?.content)) rows.set(i, row);
    }
    const blocks = [...rows.values()].flatMap((row) => row.message.content);
    const written = new Set(
      blocks.filter((b) => b.type === "tool_use" && typeof b.input?.code === "string").map((b) => b.id),
    );
    // A result with an error must not have pictures.
    const shown = new Set(
      blocks
        .filter((b) => b.type === "tool_result" && !b.is_error && written.has(b.tool_use_id))
        .map((b) => b.tool_use_id)
        .filter((id) => programs.has(id)),
    );
    if (!shown.size) return 0;
    let unsaid = rules;
    for (const [i, row] of rows) {
      let changed = false;
      for (const block of row.message.content) {
        if (block.type === "tool_use" && shown.has(block.id)) {
          block.input.code = note;
          changed = true;
        } else if (block.type === "tool_result" && shown.has(block.tool_use_id)) {
          const printed =
            typeof block.content === "string" ? [{ type: "text", text: block.content }] : (block.content ?? []);
          const legend = unsaid ? [{ type: "text", text: unsaid }] : [];
          unsaid = "";
          block.content = [...legend, ...programs.get(block.tool_use_id), ...printed];
          delete row.toolUseResult; // the CLI would send it in place of the content
          changed = true;
        }
      }
      if (changed) lines[i] = JSON.stringify(row);
    }
    replaceFile(file, lines.join("\n"), {
      fsOps: fs,
      kind: "programs",
      beforeRename: () => {
        beforeRename?.();
        const now = fs.statSync(file);
        if (now.mtimeMs !== before.mtimeMs || now.size !== before.size)
          throw new Error("The transcript changed while it was rewritten");
      },
    });
    return shown.size;
  });
}
