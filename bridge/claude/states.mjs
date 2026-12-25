// The states of a bridge session, and which state may follow which.

import { BridgeError } from "./errors.mjs";

export const SessionState = Object.freeze({
  CLOSED: "Closed",
  STARTING: "Starting",
  IDLE: "Idle",
  REQUESTING: "Requesting",
  GATED: "Gated",
  DRAINING: "Draining",
  STOPPING: "Stopping",
  FAILED: "Failed",
  UNCERTAIN: "Uncertain",
});

export const ALLOWED_TRANSITIONS = Object.freeze({
  [SessionState.CLOSED]: Object.freeze([SessionState.STARTING]),
  [SessionState.STARTING]: Object.freeze([
    SessionState.IDLE,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.IDLE]: Object.freeze([
    SessionState.REQUESTING,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.REQUESTING]: Object.freeze([
    SessionState.GATED,
    SessionState.DRAINING,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.GATED]: Object.freeze([
    SessionState.REQUESTING,
    SessionState.DRAINING,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.DRAINING]: Object.freeze([
    SessionState.IDLE,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.STOPPING]: Object.freeze([SessionState.CLOSED, SessionState.FAILED, SessionState.UNCERTAIN]),
  [SessionState.FAILED]: Object.freeze([SessionState.STOPPING, SessionState.CLOSED]),
  [SessionState.UNCERTAIN]: Object.freeze([SessionState.STOPPING, SessionState.CLOSED]),
});

export class InvalidStateTransitionError extends BridgeError {
  constructor(from, to, reason = "") {
    const why = reason ? ` (${reason})` : "";
    super("INVALID_STATE_TRANSITION", `Illegal state transition: ${from} -> ${to}${why}`, { from, to });
    this.name = "InvalidStateTransitionError";
  }
}
