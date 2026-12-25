// Removes the thinking of the last turn from the transcript, and checks that the prompt cache survives it.

import { BridgeError } from "./errors.mjs";
import { CLAUDE_FIXED_OVERHEAD } from "./launch-options.mjs";
import { SessionState } from "./states.mjs";
import { stripTailFile } from "./tail-strip/apply.mjs";
import { StripConcurrentWriteError, StripForbiddenError, StripVerificationError } from "./tail-strip/errors.mjs";
import { removeQuietly } from "./tail-strip/files.mjs";
import { verifyPostStripCacheHit } from "./tail-strip/verify.mjs";

const COOLDOWN_TURNS = 3;
const CACHE_LIFETIME_MS = 240_000;

export class TailStrip {
  #session;
  #run;
  #quota;
  #stripFile;
  #fsOps;
  // A cache miss after a strip turns it off for some turns, a second one for the rest of the session.
  #guard = { strikes: 0, cooldown_turns_remaining: 0 };
  #lastRequest = null; // of the last turn
  #beforeStrip = null; // the request that the next turn is compared with
  #anchors = new Map(); // entries that a rewind may name, by native conversation
  #backup = null; // of the last strip, until a turn has shown that Claude can go on with the new transcript

  constructor(session, { run, quota, stripFile = stripTailFile, fsOps }) {
    this.#session = session;
    this.#run = run;
    this.#quota = quota;
    this.#stripFile = stripFile;
    this.#fsOps = fsOps;
  }

  get guard() {
    return this.#guard;
  }

  get checkPending() {
    return Boolean(this.#beforeStrip);
  }

  /** After the self-check, which replaces the capabilities of the session. */
  reset() {
    this.#setGuard(this.#guard);
    this.#beforeStrip = null;
    this.#lastRequest = null;
  }

  /** The host keeps a copy of the guard, so that a new bridge process can go on with the same session. */
  adopt(guard) {
    if (this.#guard.strikes || !guard) return;
    const { strikes, cooldown_turns_remaining: turns } = guard;
    const known =
      (strikes === 1 && Number.isInteger(turns) && turns >= 0 && turns <= COOLDOWN_TURNS) ||
      (strikes === 2 && turns === 0);
    if (known) this.#setGuard({ strikes, cooldown_turns_remaining: turns });
  }

  #setGuard(guard) {
    this.#guard = guard;
    const active = Boolean(
      this.#session.enableThinkingTailStrip &&
        this.#session.selfcheck?.can_tail_strip_thinking &&
        guard.strikes < 2 &&
        guard.cooldown_turns_remaining === 0,
    );
    this.#session.capabilities.can_tail_strip_thinking = active;
    this.#session.capabilities.thinking_counts_in_later_input = !active;
  }

  /** The host saves these entries as rewind anchors, also those in the middle of a turn: they must outlive every strip. */
  protect({ uuid, rewind_safe }) {
    if (rewind_safe !== true || typeof uuid !== "string" || !uuid) return;
    const sessionId = this.#session.sessionId;
    if (!this.#anchors.has(sessionId)) this.#anchors.set(sessionId, new Set());
    this.#anchors.get(sessionId).add(uuid);
  }

  /** At the end of a turn: null unless the transcript was stripped before it. */
  checkTurn(turn) {
    const { first, last } = turn?.cacheRequestBounds() ?? {};
    this.#lastRequest = last;
    this.#dropBackup(turn);
    const before = this.#beforeStrip;
    this.#beforeStrip = null;
    if (before) return this.#compare(before, turn, first);
    if (turn?.resultEvent && this.#guard.cooldown_turns_remaining > 0) this.#coolDown();
    return null;
  }

  #dropBackup(turn) {
    const result = turn?.resultEvent;
    if (!this.#backup || !result || result.is_error || this.#backup.sessionId !== this.#session.sessionId) return;
    removeQuietly(this.#backup.path, this.#fsOps);
    this.#backup = null;
  }

  /** Compares the last request before the strip with the first one after it, never with the total of the turn. */
  #compare(before, turn, first) {
    const nextCacheRead = first?.cache_read ?? null;
    const reason = this.#incomparable(before, turn, first);
    if (reason) {
      return {
        checked: false,
        comparable: false,
        degrade: false,
        reason: `不可比较 / Incomparable: ${reason}`,
        nextCacheRead,
        baseline: before.prevCacheRead || before.prevCacheWrite,
      };
    }
    const check = verifyPostStripCacheHit({
      prevCacheRead: before.prevCacheRead,
      prevCacheWrite: before.prevCacheWrite,
      nextCacheRead,
      minCacheableTokens: this.#session.capabilities.min_cacheable_prefix_tokens,
      fixedDeltaTokens: CLAUDE_FIXED_OVERHEAD.resumeFixedDeltaTokens,
    });
    if (check.degrade) {
      const strikes = this.#guard.strikes + 1;
      this.#setGuard({ strikes, cooldown_turns_remaining: strikes === 1 ? COOLDOWN_TURNS : 0 });
      this.#session.emitWarning("TAIL_STRIP_CACHE_MISS_DEGRADED", check.reason, {
        ...check,
        tail_strip_guard: this.#guard,
      });
    }
    return check;
  }

  #incomparable(before, turn, first) {
    if (!first?.model || !before.model) return "model identity missing";
    if (first.model !== before.model) return "model changed";
    if (this.#session.sessionId !== before.sessionId) return "native session changed";
    if (turn?.systemFingerprint !== before.systemFingerprint) return "system prefix changed";
    if (!turn?.startedAt || turn.startedAt < before.atMs || Date.now() - before.atMs > CACHE_LIFETIME_MS)
      return "cache comparison window expired";
    if ((first.cache_read ?? null) === null) return "first request cache usage missing";
    return null;
  }

  #coolDown() {
    const remaining = this.#guard.cooldown_turns_remaining - 1;
    this.#setGuard({ strikes: 1, cooldown_turns_remaining: remaining });
    if (remaining === 0) {
      this.#session.emitWarning("TAIL_STRIP_RESTORED", "Tail strip restored after three turns without stripping", {
        tail_strip_guard: this.#guard,
      });
    }
  }

  async strip(params = {}) {
    this.#assertIdle();
    this.#assertEnabled();
    // The query of the last turn may still write to this transcript while it reports the usage of the account.
    if (this.#quota.draining) {
      await this.#quota.settle(params.drain_timeout_ms ?? 2500);
      this.#assertIdle();
      this.#assertEnabled();
      if (this.#quota.draining) return { changed: false, reason: "quota_query_draining" };
    }
    const session = this.#session;
    const sessionId = params.session_id || session.sessionId;
    const file =
      params.transcript_path || session.transcriptPath || session.transcriptResolver?.(sessionId, session.cwd);
    if (!file) throw new BridgeError("TRANSCRIPT_PATH_REQUIRED", "transcript_path is required for tail strip");

    let result;
    try {
      result = this.#stripFile(file, {
        guard: {
          state: session.state,
          activeProcess: this.#run.child,
          activeQuery: this.#run.query,
          hasOpenTools: session.pendingTools.hasOpenTools(),
        },
        backupDir: session.backupDir,
        fsOps: this.#fsOps,
        protectedUuids: [
          ...(Array.isArray(params.protected_uuids) ? params.protected_uuids : []),
          ...(this.#anchors.get(sessionId) ?? []),
          session.lastTurnSummary?.safe_rewind_anchor,
        ].filter(Boolean),
      });
    } catch (err) {
      this.#warnAbout(err);
      throw err;
    }
    if (result.changed) {
      this.#backup = { path: result.backupPath, sessionId };
      this.#expectCacheHit();
      session.emit("tail_stripped", result);
    }
    return result;
  }

  #assertIdle() {
    const { state, pendingTools } = this.#session;
    if (state === SessionState.IDLE && this.#run.empty && !pendingTools.hasOpenTools()) return;
    throw new StripForbiddenError(
      `Tail strip forbidden: state=${state}, activeReader=${this.#run.reading}, openTools=${pendingTools.hasOpenTools()}`,
      {
        state,
        activeReader: this.#run.reading,
        activeChild: Boolean(this.#run.child),
        activeQuery: Boolean(this.#run.query),
        hasOpenTools: pendingTools.hasOpenTools(),
      },
    );
  }

  #assertEnabled() {
    const { can_tail_strip_thinking } = this.#session.capabilities;
    if (can_tail_strip_thinking && this.#session.enableThinkingTailStrip) return;
    throw new BridgeError("TAIL_STRIP_DISABLED", "Tail thinking strip is disabled or degraded for this session", {
      can_tail_strip_thinking,
    });
  }

  #expectCacheHit() {
    const last = this.#lastRequest;
    const summary = this.#session.lastTurnSummary;
    if (!last || !summary) return;
    this.#beforeStrip = {
      model: last.model,
      sessionId: summary.session_id,
      atMs: summary.at_ms,
      systemFingerprint: summary.system_fingerprint,
      prevCacheRead: last.cache_read ?? 0,
      prevCacheWrite: last.cache_write ?? 0,
    };
  }

  #warnAbout(err) {
    if (err instanceof StripVerificationError) {
      const code = err.details?.skippedRestoreDueToConcurrentAppend
        ? "TAIL_STRIP_RESTORE_SKIPPED_CONCURRENT_APPEND"
        : "TAIL_STRIP_VERIFICATION_FAILED_RESTORED";
      this.#session.emitWarning(code, err.message, err.details);
    } else if (err instanceof StripConcurrentWriteError) {
      this.#session.emitWarning("TAIL_STRIP_CONCURRENT_MODIFICATION", err.message, err.details);
    }
  }
}
