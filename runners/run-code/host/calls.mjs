// What the sandbox asks of its call: log lines, calls of host tools, and how to show their results.
import { workerData } from "node:worker_threads";
import { isCallMutable, sendToParent } from "../call.mjs";
import { readStack } from "../errors.mjs";
import { omittedKeys, resultText } from "../model_view.mjs";

const MAX_LOG_LINES = 500;
const MAX_LOG_CHARS = 256 * 1024;

let rpcSeq = 0;

export const callOperations = {
  log(state, level, text) {
    if (!isCallMutable(state)) return;
    const room = MAX_LOG_CHARS - state.logChars;
    if (state.logs.length >= MAX_LOG_LINES || room <= 0) {
      state.dropped[0] += 1;
      if (level === "error") state.dropped[1] += 1;
      return;
    }
    const whole = level === "log" ? text : `[${level}] ${text}`;
    const line = whole.slice(0, room);
    const truncated = line.length < whole.length;
    if (truncated) state.logsTruncated = true;
    state.logs.push(line);
    state.logChars += line.length;
    sendToParent({ type: "log_line", call_id: state.callId, line, truncated });
  },

  /** Asks for a call of a host tool. One that comes after the end of the script is not made, and gets no answer. */
  rpc(state, tool, args, callback) {
    if (!isCallMutable(state)) {
      state.lateCalls.push(tool);
      return;
    }
    const reqId = `req_${workerData.workerGen}_${++rpcSeq}`;
    state.pendingRpc.set(reqId, { tool, callback });
    sendToParent({ type: "rpc_call", req_id: reqId, call_id: state.callId, tool, args: JSON.parse(args) });
  },

  /** What earlier scripts of the session have stored: the JSON of each value by its key, all as text. */
  stored: (state) => JSON.stringify(state.stored),

  /** Hands a value to the host at once, so it is kept however the script ends. No text: the key is forgotten. */
  store(state, key, text) {
    if (isCallMutable(state)) sendToParent({ type: "store", call_id: state.callId, key, text: text ?? null });
  },

  /** Remembers which tool a result comes from, and what it is a part of: the model gets it as text, or shortened. */
  registerToolResult(state, tool, result, whole = result) {
    if (result !== null && typeof result === "object") state.toolResultViews.set(result, { tool, whole });
  },

  /** The text of a tool result, or of a list of them. Empty for every other value. */
  resultText: (state, value) => resultText(state.toolResultViews, value) ?? "",

  /** The fields of a tool result that the model does not need to see, as text: no object of this realm goes in. */
  omitToolKeys(state, result) {
    const omit = omittedKeys(state.toolResultViews.get(result)?.tool, result);
    return omit.length === 0 ? "" : JSON.stringify(Object.fromEntries(omit.map((key) => [key, true])));
  },

  errorText(state, stack, message) {
    const { text, frames } = readStack(String(stack), String(message), state.wrapperEnd);
    return [text, ...frames.map((frame) => `    ${frame}`)].join("\n");
  },
};
