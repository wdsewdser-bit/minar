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
