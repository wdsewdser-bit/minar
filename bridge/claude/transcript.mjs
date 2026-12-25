// Reads the transcript that the Claude CLI writes.

import fs from "node:fs";

const parsed = (line) => {
  try {
    return JSON.parse(line);
  } catch {
    return null; // The CLI may be writing this line.
  }
};

/** Whether a rewind can end at this message: an answer of this conversation that leaves no tool open. */
export function hasRewindAnchor(file, sessionId, anchor) {
  if (!file || typeof anchor !== "string" || !anchor) return false;
  let transcript;
  try {
    transcript = fs.readFileSync(file, "utf8");
  } catch {
    return false;
  }
  // A transcript has many megabytes, and only a few of its lines name the anchor.
  const name = JSON.stringify(anchor);
  return transcript.split("\n").some((line) => {
    const row = line.includes(name) ? parsed(line) : null;
    const content = row?.message?.content;
    return (
      row?.uuid === anchor &&
      row.type === "assistant" &&
      row.isSidechain !== true &&
      (row.sessionId == null || row.sessionId === sessionId) &&
      Array.isArray(content) &&
      content.some(
        (block) => typeof block?.type === "string" && !["thinking", "redacted_thinking"].includes(block.type),
      ) &&
      !content.some((block) => block?.type === "tool_use")
    );
  });
}

/** Waits until the transcript ends with a complete line and has a result for each of these tool calls. */
export async function waitForToolResults(file, ids, timeoutMs) {
  if (!file || !ids.length) return false;
  const deadline = Date.now() + timeoutMs;
  const seen = new Set();
  let offset = 0;
  let inode;
  for (;;) {
    try {
      const handle = await fs.promises.open(file, "r");
      try {
        const stat = await handle.stat();
        if (stat.ino !== inode || stat.size < offset) {
          inode = stat.ino;
          offset = 0;
          seen.clear();
        }
        if (stat.size > offset) {
          const bytes = Buffer.alloc(stat.size - offset);
          const { bytesRead } = await handle.read(bytes, 0, bytes.length, offset);
          const complete = bytes.subarray(0, bytesRead).lastIndexOf(10) + 1;
          offset += complete;
          for (const line of bytes.toString("utf8", 0, complete).split("\n")) {
            const row = line.includes("tool_result") ? parsed(line) : null;
            const content = row?.type === "user" && Array.isArray(row.message?.content) ? row.message.content : [];
            for (const block of content) if (block?.type === "tool_result") seen.add(block.tool_use_id);
          }
          if (offset === stat.size && ids.every((id) => seen.has(id))) return true;
        }
      } finally {
        await handle.close();
      }
    } catch {
      /* not created yet */
    }
    if (Date.now() >= deadline) return false;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}
