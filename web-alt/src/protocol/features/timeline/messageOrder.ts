/** A message that starts a turn or steers one. */
export const isTurnInput = (m: { role?: string }) => m.role === "user" || m.role === "system_notification";

/** An input and everything that answered it. An input that runs again gives its turn a new number. */
interface Turn {
  no: number;
}

/** A turn from top to bottom: its input, its work with the inputs that came into it, and what no run took. */
const INPUT = 0;
const WORK = 1;
const LEFT_OVER = 2;
const PARTS = 3;

interface Place {
  turn: Turn;
  part: number;
}

/** The order of the turns, brought up to date event by event. */
export interface TurnOrder {
  runs: Map<string, Turn>;
  /** The inputs that have found their place, by message id. */
  inputs: Map<string, Place>;
  /** The inputs that wait, oldest first, with the place they get when no run takes them. */
  waiting: Map<string, Place>;
  last: Turn;
}

export const createTurnOrder = (): TurnOrder => ({
  runs: new Map(),
  inputs: new Map(),
  waiting: new Map(),
  last: { no: 0 },
});

export function queueInput(order: TurnOrder, messageId: string): void {
  order.waiting.set(messageId, { turn: order.last, part: LEFT_OVER });
}

/** The run that is open has taken the input between two of its steps. */
export function joinTurn(order: TurnOrder, messageId: string): void {
  order.waiting.delete(messageId);
  order.inputs.set(messageId, { turn: order.last, part: WORK });
}

/** The input waits no longer, and no run has taken it. */
export function leaveOver(order: TurnOrder, messageId: string): void {
  const place = order.waiting.get(messageId);
  if (!place) return;
  order.waiting.delete(messageId);
  order.inputs.set(messageId, place);
}

export function startTurn(order: TurnOrder, runId: string, messageId: string): void {
  const before = order.inputs.get(messageId);
  const turn = before?.part === INPUT ? before.turn : { no: 0 };
  turn.no = order.last.no + 1;
  order.last = turn;
  order.runs.set(runId, turn);
  if (!messageId) return;
  if (order.waiting.has(messageId)) {
    // Inputs run in the order in which they came: one that still waits from before this one was passed over.
    for (const id of order.waiting.keys()) {
      if (id === messageId) break;
      leaveOver(order, id);
    }
    order.waiting.delete(messageId);
  }
  order.inputs.set(messageId, { turn, part: INPUT });
}

function positionOf(m: { message_id: string; run_id?: string }, order: TurnOrder): number | undefined {
  if (order.waiting.has(m.message_id)) return (order.last.no + 1) * PARTS;
  const place = order.inputs.get(m.message_id);
  const turn = place?.turn ?? (m.run_id ? order.runs.get(m.run_id) : undefined);
  return turn && turn.no * PARTS + (place?.part ?? WORK);
}

/**
 * The messages turn by turn, and at the end the inputs that wait. The log has them in the order in which they were stored:
 * an answer is stored when it is complete, and the next question can be there before it.
 */
export function orderMessages<M extends { message_id: string; run_id?: string }>(messages: M[], order: TurnOrder): M[] {
  let position = 0;
  let sorted = true;
  const rows = messages.map((message) => {
    const before = position;
    // A message that names no known run stays behind the one before it.
    position = positionOf(message, order) ?? before;
    if (position < before) sorted = false;
    return { message, position };
  });
  return sorted ? messages : rows.sort((a, b) => a.position - b.position).map((row) => row.message);
}
