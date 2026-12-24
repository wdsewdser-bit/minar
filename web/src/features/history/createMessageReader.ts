import { batch, createSignal, onCleanup } from "solid-js";
import { errorText } from "../../lib/errors.ts";
import type { TextChunk } from "../../rpc/methods.ts";
import { type HistoryClient, readHistoryAnchor, readHistoryText, type ScopedHit } from "./searchQuery.ts";

export type MessageReader = ReturnType<typeof createMessageReader>;

/** Reads one old message, a piece at a time. */
export function createMessageReader(client: () => HistoryClient) {
  const [hit, setHit] = createSignal<ScopedHit>();
  const [body, setBody] = createSignal<TextChunk>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  let generation = 0;
  onCleanup(() => generation++);

  const read = async (from: ScopedHit, offset?: number) => {
    const own = ++generation;
    setBusy(true);
    setError("");
    try {
      const page = await (offset === undefined
        ? readHistoryAnchor(client(), from.target.session_id, from)
        : readHistoryText(client(), from.target.session_id, from, offset));
      if (own === generation) setBody({ ...page, text: (body()?.text ?? "") + page.text });
    } catch (e) {
      if (own === generation) setError(errorText(e));
    } finally {
      if (own === generation) setBusy(false);
    }
  };
  return {
    hit,
    body,
    busy,
    error,
    open: (next: ScopedHit) => {
      batch(() => {
        setHit(next);
        setBody(undefined);
      });
      return read(next);
    },
    /** The next piece, or once more the one that failed. */
    readOn: () => read(hit()!, body()?.next_offset ?? undefined),
    close: () => {
      generation++;
      batch(() => {
        setHit(undefined);
        setBody(undefined);
        setError("");
        setBusy(false);
      });
    },
  };
}
