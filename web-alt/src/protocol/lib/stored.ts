type Accessor<T> = () => T;
function createSignal<T>(initial: T): [Accessor<T>, (next: T | ((prev: T) => T)) => T] {
  let current = initial;
  return [
    () => current,
    (next) => {
      current = typeof next === "function" ? (next as (prev: T) => T)(current) : next;
      return current;
    },
  ];
}
import { readStored, writeStored } from "./storage.ts";

export { readStored, writeStored };

/** A signal with a value that this browser keeps. A saved value that is no longer allowed counts as missing. */
export function storedSignal<T extends string | boolean>(
  name: string,
  allowed: readonly T[],
  fallback: T,
): [Accessor<T>, (value: T) => void] {
  const saved = readStored(name);
  const [value, setValue] = createSignal<T>(allowed.find((option) => String(option) === saved) ?? fallback);
  return [
    value,
    (next) => {
      setValue(() => next);
      writeStored(name, String(next));
    },
  ];
}
