// The states of a bridge session, and which state may follow which.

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

export class InvalidStateTransitionError extends Error {
  constructor(from, to, reason = "") {
    super(`Illegal state transition: ${from} -> ${to}${reason ? ` (${reason})` : ""}`);
    this.name = "InvalidStateTransitionError";
    this.code = "INVALID_STATE_TRANSITION";
    this.from = from;
    this.to = to;
    this.reason = reason;
  }
}
