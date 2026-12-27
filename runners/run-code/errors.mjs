// Errors of a script as data for the model.

/** The name of the script in stack traces. */
export const SCRIPT_NAME = "run_code.mjs";
/** How the name of a function from `load` ends there. */
const STORED_NAME = ".stored.mjs";

function safeJsonClone(val) {
  if (val === undefined) return undefined;
  try {
    return JSON.parse(JSON.stringify(val));
  } catch {
    return String(val);
  }
}

/**
 * Split a stack trace into the text of the error and the frames of the script. The other frames belong to Node and to
 * this runner: they say nothing to the model and hold local paths.
 */
export function readStack(stack, message, wrapperEnd) {
  const at = message ? stack.indexOf(message) : -1;
  const end = at < 0 ? 0 : at + message.length;
  const firstFrame = stack.slice(end).search(/\n\s+at /);
  if (firstFrame < 0) return { text: stack, frames: [] };
  const lines = stack.slice(end + firstFrame + 1).split("\n");
  const isOfScript = (line) =>
    line.includes(`${STORED_NAME}:`) || (line.includes(`${SCRIPT_NAME}:`) && !line.includes(wrapperEnd));
  return { text: stack.slice(0, end + firstFrame), frames: lines.map((line) => line.trim()).filter(isOfScript) };
}

/** Whatever a script has thrown. Its properties may throw as well. */
export function serializeError(err, wrapperEnd) {
  if (!err || typeof err !== "object") return { code: "EXEC_ERROR", message: String(err) };
  let code = "EXEC_ERROR";
  let message = "execution failed";
  let stack;
  let detail;
  try {
    if (typeof err.code === "string" && err.code) code = err.code;
    else if (typeof err.name === "string" && err.name) code = err.name;
  } catch {}
  try {
    message = typeof err.message === "string" ? err.message : String(err);
  } catch {}
  try {
    stack = readStack(err.stack, message, wrapperEnd).frames.join("\n") || undefined;
  } catch {}
  try {
    detail = safeJsonClone(err.detail);
  } catch {}
  return {
    code,
    message,
    ...(stack !== undefined ? { stack } : {}),
    ...(detail !== undefined ? { detail } : {}),
  };
}
