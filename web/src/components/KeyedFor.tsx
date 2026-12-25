import { createMemo, For, type JSX, Show } from "solid-js";

/**
 * Rows that belong to the id of their item. For compares the items themselves, so a list that arrives as fresh copies
 * would rebuild every row and take keyboard focus and selected text with it.
 */
export function KeyedFor<T extends object>(props: {
  each: readonly T[];
  by: (item: T) => string;
  /** What an empty list shows. */
  fallback?: JSX.Element;
  children: (item: () => T) => JSX.Element;
}) {
  const items = createMemo(() => new Map(props.each.map((item) => [props.by(item), item])));
  return (
    <For each={[...items().keys()]} fallback={props.fallback}>
      {(id) => <Show when={items().get(id)}>{(item) => props.children(item)}</Show>}
    </For>
  );
}
