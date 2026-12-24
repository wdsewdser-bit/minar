import { type Accessor, createSignal } from "solid-js";

/** What this browser keeps under a name, or null. Releases before 1.0 saved it as harness.<name>. */
export function readStored(name: string): string | null {
  try {
    const storage = globalThis.localStorage;
    return storage?.getItem(`minar.${name}`) ?? storage?.getItem(`harness.${name}`) ?? null;
  } catch {
    return null;
  }
}

/** Keeps a value in this browser. Where that is not allowed, the value lasts until the next reload. */
export function writeStored(name: string, value: string): void {
  try {
    globalThis.localStorage?.setItem(`minar.${name}`, value);
  } catch {
    // Some private windows have no storage.
  }
}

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
