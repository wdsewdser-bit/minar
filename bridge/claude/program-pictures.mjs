// Puts pictures of the programs that the model just wrote into the transcript of the CLI, before its next request reads
// them. Only that batch is changed, which no cache holds yet.

import { rewriteAfterBatch } from "./transcript-rewrite.mjs";

export const PROGRAM_TOOL = "mcp__harness__run_code";

/**
 * Changes the calls of `programs` (id to blocks of pictures) that succeeded, and returns how many. The other lines keep
 * every byte. `note` takes the place of a program; `rules` for reading the pictures go to the first one.
 */
export async function showPrograms({ programs, note, rules, ...batch }) {
  let count = 0;
  await rewriteAfterBatch({ ...batch, kind: "programs" }, (lines) => {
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
    if (!shown.size) return null;
    count = shown.size;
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
    return lines;
  });
  return count;
}
