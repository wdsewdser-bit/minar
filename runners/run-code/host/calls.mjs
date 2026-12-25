// What the sandbox asks of its call: log lines, calls of host tools, and how to show their results.
import { workerData } from "node:worker_threads";
import { isCallMutable, sendToParent } from "../call.mjs";
import { readStack } from "../errors.mjs";
import { omittedKeys } from "../model_view.mjs";

const MAX_LOG_LINES = 500;
const MAX_LOG_CHARS = 256 * 1024;

const workerGen = Number(workerData?.workerGen) || 1;
let rpcSeq = 0;

export const callOperations = {
  callId: (state) => state.callId,

  onAbort(state, callback) {
    if (!isCallMutable(state)) return false;
    state.guestAbortCb = callback;
    return true;
  },

  log(state, level, text) {
    if (!isCallMutable(state)) return false;
    const room = MAX_LOG_CHARS - state.logChars;
    if (state.logs.length >= MAX_LOG_LINES || room <= 0) {
      state.droppedLogCalls += 1;
      if (level === "error") state.droppedErrorCalls += 1;
      return false;
    }
    const whole = level === "log" ? text : `[${level}] ${text}`;
    const line = whole.slice(0, room);
    const truncated = line.length < whole.length;
    if (truncated) state.logsTruncated = true;
    state.logs.push(line);
    state.logChars += line.length;
    sendToParent({ type: "log_line", call_id: state.callId, line, truncated });
    return true;
  },

  rpc(state, tool, args, callback) {
    if (!isCallMutable(state)) {
      if (state.draining) state.lateCalls.push(tool);
      return false;
    }
    const reqId = `req_${workerGen}_${++rpcSeq}`;
    state.pendingRpc.set(reqId, { tool, callback });
    sendToParent({ type: "rpc_call", req_id: reqId, call_id: state.callId, tool, args: JSON.parse(args) ?? {} });
    return true;
  },

  registerToolResult(state, tool, result) {
    const isShortened = tool === "h.read" || tool === "h.bash";
    if (!isShortened || !isCallMutable(state) || result === null || typeof result !== "object") return false;
    if (Array.isArray(result)) return false;
    state.toolResultViews.set(result, tool);
    return true;
  },

  /** The fields of a tool result that the model does not need to see, as text: no object of this realm goes in. */
  omitToolKeys(state, result) {
    const tool = result !== null && typeof result === "object" ? state.toolResultViews.get(result) : undefined;
    const omit = tool ? omittedKeys(tool, result) : [];
    return omit.length === 0 ? "" : JSON.stringify(Object.fromEntries(omit.map((key) => [key, true])));
  },

  errorText(state, stack, message) {
    const { text, frames } = readStack(String(stack), String(message), state.wrapperEnd);
    return [text, ...frames.map((frame) => `    ${frame}`)].join("\n");
  },
};
