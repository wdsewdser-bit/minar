import { bytesOperations } from "./bytes.mjs";
import { callOperations } from "./calls.mjs";
import { cryptoOperations } from "./crypto.mjs";
import { pathOperations } from "./path.mjs";
import { timerOperations } from "./timers.mjs";
import { urlOperations } from "./url.mjs";

const operations = new Map(
  Object.entries({
    ...callOperations,
    ...timerOperations,
    ...pathOperations,
    ...bytesOperations,
    ...urlOperations,
    ...cryptoOperations,
  }),
);

/**
 * The one function of the host that a sandbox gets. Its setup (guest/) takes it away from the globals before the script
 * runs. Arguments and results are text, numbers and booleans; only callbacks and tool results come as objects, and only
 * inwards: an object of this realm in the sandbox would lead a script out of it.
 */
export function createBridge(state) {
  return (name, ...args) => operations.get(name)?.(state, ...args);
}
