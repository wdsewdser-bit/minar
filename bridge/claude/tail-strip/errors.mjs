// Why a transcript was not stripped.

export class StripForbiddenError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "StripForbiddenError";
    this.code = "STRIP_FORBIDDEN_IN_STATE";
    this.details = details;
  }
}

export class StripVerificationError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "StripVerificationError";
    this.code = "TAIL_STRIP_VERIFICATION_FAILED";
    this.details = details;
  }
}

export class StripConcurrentWriteError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "StripConcurrentWriteError";
    this.code = "CONCURRENT_TRANSCRIPT_MODIFICATION";
    this.details = details;
  }
}
