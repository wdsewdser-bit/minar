// What the server can ask of the bridge. protocol.json has the same names, and the server reads it.

import { readFileSync } from "node:fs";
import { BridgeError } from "./errors.mjs";

const protocol = JSON.parse(readFileSync(new URL("./protocol.json", import.meta.url), "utf8"));
export const PROTOCOL_VERSION = protocol.version;

async function startTurn(session, params) {
  const { accepted, turn_id, transport, rewind_used, completion } = await session.sendTurn(params);
  completion.catch(() => {}); // The events tell how the turn ends.
  return { accepted, turn_id, transport, rewind_used };
}

/**
 * Each handler gets the session and the parameters, and returns the result. One that has to answer at an exact point
 * calls `respond` itself and returns nothing.
 */
export const OPERATIONS = {
  ping: (session) => ({ pong: true, protocol_version: PROTOCOL_VERSION, state: session.state, ts: Date.now() }),
  initialize: async (session, params) => ({
    protocol_version: PROTOCOL_VERSION,
    ...(await session.initialize(params)),
  }),

  hot_arm: (session, params) => session.hot.arm(params),
  hot_park_stream: (session, params) => session.hot.parkStream(params),
  hot_park_wait: (session, params) => session.hot.parkWait(params),
  async hot_fence(session, params, respond) {
    await session.hot.freeze(params);
    // The answer goes out before the marker, which ends the stream for the old server. Whether the events before it are
    // stored is for the server to confirm.
    respond({ fenced: true });
    session.emit("hot_fence", { deploy_id: params.deploy_id });
  },
  hot_release: (session, params) => session.hot.release(params),
  hot_terminate: (session, params) => session.hot.release(params, true),

  usage: (session, params) => (params.fresh === true ? session.sampleUsage(params.run_id) : session.queryUsageFrame()),
  status: (session) => session.getStatus(),
  cache_baseline: (session, params) => session.cache.baseline(params),
  restore_cache_baseline: (session, params) => session.cache.restore(params),
  cache_keepalive: (session, params) => session.cache.keepalive(params),

  send_turn: startTurn,
  rewind(session, params) {
    if (!params.resume_session_at)
      throw new BridgeError("UNSAFE_REWIND_ANCHOR", "A rewind names its anchor in resume_session_at");
    return startTurn(session, params);
  },
  steer: (session, params) => session.steer(params.content ?? ""),
  async interrupt(session, params) {
    const { interrupted, transport, receipt, request_id } = await session.interrupt(params.reason || "rpc_interrupt");
    return { interrupted, transport, receipt, request_id };
  },
  strip_tail: (session, params) => session.stripTail(params),
  /** The process ends after the answer. */
  shutdown: (session, params) => session.stop(params.reason || "rpc_shutdown"),
};
