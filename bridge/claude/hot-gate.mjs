// Holds a turn while a new server takes over ("hot deployment").

import { INTERACTIVE } from "./channel.mjs";
import { BridgeError } from "./errors.mjs";
import { SessionState } from "./states.mjs";

/**
 * A deployment hold belongs to exactly one current turn. The keeper owns its deadline; an SDK hook timeout is a crash,
 * not a release signal.
 */
export class HotGate {
  #session;

  constructor(session) {
    this.#session = session;
  }

  arm({ deploy_id, turn_id }) {
    const turn = this.#session.activeTurn;
    if (!Number.isSafeInteger(deploy_id) || deploy_id <= 0)
      throw new BridgeError("INVALID_ARGUMENT", "Expected deploy_id");
    if (
      turn?.transport !== "sdk" ||
      this.#session.channel === INTERACTIVE ||
      turn.interrupted ||
      (turn_id != null && turn.turnId !== turn_id) ||
      ![SessionState.REQUESTING, SessionState.GATED].includes(this.#session.state)
    ) {
      return { armed: false };
    }
    if (turn.hotGate) throw new BridgeError("HOT_ALREADY_ARMED", "Turn already has a deployment gate");
    const gate = (turn.hotGate = { id: deploy_id });
    // Outlive prepare + pre-drain + rendezvous + abort grace. After the
    // ordered fence only the keeper can decide which writer owns the turn.
    gate.timer = setTimeout(() => {
      if (this.#session.activeTurn === turn && turn.hotGate === gate) this.release({ deploy_id });
    }, 300_000);
    gate.timer.unref?.();
    return { armed: true, turn_id: turn.turnId };
  }

  parkWait({ deploy_id, tool_use_ids }) {
    const turn = this.#session.activeTurn;
    const gate = turn?.hotGate;
    if (!gate || gate.id !== deploy_id || gate.resume || gate.waitBlocked) return { parked: false };
    // A completed top-level model stream, not merely an early tool_use block.
    // A mixed batch or an in-SDK child still has work outside these host waits.
    const open = this.#session.pendingTools.listOpen().map((t) => t.id);
    const saved = new Set(tool_use_ids);
    if (
      this.#session.state !== SessionState.GATED ||
      !turn.hotMessageEnded ||
      turn.hotNested ||
      !open.length ||
      open.length !== saved.size ||
      !open.every((id) => saved.has(id))
    ) {
      return { parked: false };
    }
    gate.waitBlocked = true;
    this.#session.emit("hot_parked", { deploy_id });
    return { parked: true };
  }

  // Cut a turn that is still inside one model stream (long thinking/text). The brain has
  // already seen every event up to this point, and nothing is open on the host side, so
  // the keeper can hold the rest of stdout for the new brain; later tool calls are
  // deferred by the MCP admission block and replayed after GO.
  parkStream({ deploy_id }) {
    const turn = this.#session.activeTurn;
    const gate = turn?.hotGate;
    if (!gate || gate.id !== deploy_id) return { parked: false, reason: "not armed" };
    if (gate.resume || gate.waitBlocked || gate.streamBlocked) return { parked: false, reason: "already parked" };
    // Named so a rendezvous timeout can say what refused the cut.
    const reason = this.#session.pendingTools.hasOpenTools()
      ? "open tools"
      : this.#session.state !== SessionState.REQUESTING
        ? `state ${this.#session.state}`
        : turn.hotNested
          ? "nested SDK work"
          : turn.interrupted
            ? "interrupted"
            : turn.windowTransition
              ? "window transition"
              : turn.hotVerdict
                ? "undelivered deploy verdict"
                : turn.hostCalls?.size
                  ? "host calls in flight"
                  : null;
    if (reason) return { parked: false, reason };
    gate.streamBlocked = true;
    this.#session.emit("hot_parked", { deploy_id });
    return { parked: true };
  }

  canFence({ deploy_id }) {
    const gate = this.#session.activeTurn?.hotGate;
    if (!gate || gate.id !== deploy_id || !(gate.resume || gate.waitBlocked || gate.streamBlocked))
      throw new BridgeError("HOT_NOT_PARKED", "No matching parked batch");
  }

  async freeze(params) {
    this.canFence(params);
    const turn = this.#session.activeTurn;
    const gate = turn.hotGate;
    // The SDK iterator and PostToolBatch are concurrent. A late buffered
    // message_start can issue window.observe or team.sent after the hook parks.
    // Drain admitted control calls and keep later ones local until GO/rollback.
    gate.hostRelease ??= Promise.withResolvers();
    await Promise.allSettled(turn.hostCalls ?? []);
    this.canFence(params);
    clearTimeout(gate.timer);
  }

  async hostCall(work) {
    const turn = this.#session.activeTurn;
    const fence = turn?.hotGate?.hostRelease;
    if (fence && !(await fence.promise)) throw new Error("Deployment recovery failed");
    const pending = work();
    if (!turn) return pending;
    (turn.hostCalls ??= new Set()).add(pending);
    try {
      return await pending;
    } finally {
      turn.hostCalls.delete(pending);
    }
  }

  release({ deploy_id, line }, terminate = false) {
    const turn = this.#session.activeTurn;
    const gate = turn?.hotGate;
    if (!gate || gate.id !== deploy_id) return { released: false };
    clearTimeout(gate.timer);
    delete turn.hotGate;
    gate.hostRelease?.resolve(!terminate);
    const outcome = { line, terminate };
    if (gate.resume) gate.resume.resolve(outcome);
    // A verdict before the first batch is context, not an armed gate.
    else if (line || terminate) turn.hotVerdict = outcome;
    return { released: true };
  }

  async holdBatch(turn, decision) {
    const gate = turn.hotGate;
    let outcome = turn.hotVerdict;
    delete turn.hotVerdict;
    if (gate && !outcome?.terminate) {
      // Overlapping callbacks must not replace an earlier hook's resolver.
      const first = !gate.resume;
      const resume = (gate.resume ??= Promise.withResolvers());
      if (first) this.#session.emit("hot_parked", { deploy_id: gate.id });
      const released = await resume.promise;
      if (released.terminate || (first && released.line)) outcome = released;
    }
    if (!outcome) return decision;
    if (outcome.terminate) return { continue: false, stopReason: outcome.line || "Harness deployment recovery failed" };
    if (!outcome.line) return decision;
    const prior = decision.hookSpecificOutput;
    return {
      ...decision,
      hookSpecificOutput: {
        ...prior,
        hookEventName: "PostToolBatch",
        additionalContext: [prior?.additionalContext, outcome.line].filter(Boolean).join("\n\n"),
      },
    };
  }

  end(reason) {
    const gate = this.#session.activeTurn?.hotGate;
    if (gate) this.release({ deploy_id: gate.id, line: reason }, true);
  }
}
