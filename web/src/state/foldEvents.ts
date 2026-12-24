import { compareSeq, sortedBySeq } from "../lib/seq.ts";
import type { DurableEvent } from "../types.ts";

type Events = readonly DurableEvent[];

interface Fold<S> {
  /** How much of the list the state has seen. Some lists grow in place. */
  length: number;
  last: DurableEvent;
  lastSeq: string;
  state: S;
}

/** The states of the latest lists. A list that nobody shows any more is collected together with its state. */
export interface FoldCache<S> {
  byList: WeakMap<Events, Fold<S>>;
  recent: WeakRef<Events>[];
}

export const createFoldCache = <S>(): FoldCache<S> => ({ byList: new WeakMap(), recent: [] });

/** The ends alone say too little: content that was left out at first replaces an event in the middle. */
function continues(events: Events, list: Events, length: number): boolean {
  for (let i = 0; i < length; i++) if (events[i] !== list[i]) return false;
  return true;
}

/** The state of the longest list that `events` continues. That list loses it, because the state moves on. */
function takePrefix<S>({ byList, recent }: FoldCache<S>, events: Events): Fold<S> | undefined {
  let best: { list: Events; fold: Fold<S> } | undefined;
  for (const ref of recent) {
    const list = ref.deref();
    const fold = list && byList.get(list);
    if (!fold || list === events || fold.length >= events.length || fold.length <= (best?.fold.length ?? 0)) continue;
    if (continues(events, list, fold.length)) best = { list, fold };
  }
  if (best) byList.delete(best.list);
  return best?.fold;
}

/**
 * Folds the events of a session into a state, in the order of their seq. A list that continues one of the `maxRecent` latest
 * lists goes on from the state of that list, so a new event costs one step and not a pass over the whole session.
 *
 * An event out of order starts the fold again, and so does one for which `restarts` says that it changes what earlier events
 * mean. `init` gets the whole list to prepare for such events.
 */
export function foldEvents<S>(
  cache: FoldCache<S>,
  maxRecent: number,
  events: Events,
  init: (events: Events) => S,
  step: (state: S, event: DurableEvent) => void,
  restarts?: (state: S, event: DurableEvent) => boolean,
): S {
  if (events.length === 0) return init(events);
  const known = cache.byList.get(events);
  const fold = known && events[known.length - 1] === known.last ? known : takePrefix(cache, events);

  const goOn = ({ length, state, lastSeq }: Fold<S>) => {
    for (const event of events.slice(length)) {
      if (compareSeq(event.seq, lastSeq) < 0 || restarts?.(state, event)) return start();
      step(state, event);
      lastSeq = event.seq;
    }
    return { state, lastSeq };
  };
  const start = () => {
    const state = init(events);
    const sorted = sortedBySeq(events);
    for (const event of sorted) step(state, event);
    return { state, lastSeq: sorted[sorted.length - 1].seq };
  };

  if (fold?.length === events.length) return fold.state;
  const next = fold ? goOn(fold) : start();
  cache.byList.set(events, { ...next, length: events.length, last: events[events.length - 1] });
  if (!known) {
    const others = cache.recent.filter((ref) => {
      const list = ref.deref();
      return list && cache.byList.has(list);
    });
    cache.recent = [new WeakRef(events), ...others].slice(0, maxRecent);
  }
  return next.state;
}
