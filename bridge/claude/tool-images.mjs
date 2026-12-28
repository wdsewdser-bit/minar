// The images that the tools of the Harness return.

const PATH_LINE = /^\[Image: source: [^\]]*\]$/;

/**
 * Claude Code stores each image of a tool in a file of its own and tells the model the path in a line of text. Nobody
 * opens these files, and the line is paid for with every picture and read again with every request.
 */
async function withoutPaths({ tool_response: blocks }) {
  if (!Array.isArray(blocks)) return {};
  const updatedToolOutput = blocks.filter(({ type, text }) => type !== "text" || !PATH_LINE.test(text));
  if (updatedToolOutput.length === blocks.length) return {};
  return { hookSpecificOutput: { hookEventName: "PostToolUse", updatedToolOutput } };
}

export const PLAIN_IMAGES = { matcher: "mcp__harness__.*", hooks: [withoutPaths] };
