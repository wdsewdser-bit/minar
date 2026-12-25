// Why a transcript was not stripped.

import { BridgeError } from "../errors.mjs";

export class StripForbiddenError extends BridgeError {
  constructor(message, details) {
    super("STRIP_FORBIDDEN_IN_STATE", message, details);
  }
}

export class StripVerificationError extends BridgeError {
  constructor(message, details) {
    super("TAIL_STRIP_VERIFICATION_FAILED", message, details);
  }
}

export class StripConcurrentWriteError extends BridgeError {
  constructor(message, details) {
    super("CONCURRENT_TRANSCRIPT_MODIFICATION", message, details);
  }
}
