import { requireMutable } from "../call.mjs";

/** An operation that answers in JSON: `ok` and the fields of its result, or the error that it threw. */
export function answering(run) {
  return (state, ...args) => {
    try {
      return JSON.stringify({ ok: true, ...run(state, ...args) });
    } catch (err) {
      return JSON.stringify({
        ok: false,
        name: err?.name || "Error",
        code: err?.code,
        message: err?.message || String(err),
      });
    }
  };
}

/** One that changes what the host keeps for the script: refused once the script has ended. */
export const changing = (run) =>
  answering((state, ...args) => {
    requireMutable(state);
    return run(state, ...args);
  });
