import assert from "node:assert/strict";
import { test } from "node:test";

test("the inspector starts closed where it would cover the chat, and a stored choice wins", async () => {
  const saved = ["localStorage", "matchMedia"].map(
    (key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const,
  );
  const openOnLoad = async (name: string, wide: boolean, stored: string | null) => {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: { getItem: (key: string) => (/inspector.*open/i.test(key) ? stored : null) },
    });
    Object.defineProperty(globalThis, "matchMedia", { configurable: true, value: () => ({ matches: wide }) });
    return (await import(`../../src/lib/prefs.ts?${name}`)).inspectorOpenPref();
  };
  try {
    assert.equal(await openOnLoad("phone", false, null), false);
    assert.equal(await openOnLoad("desktop", true, null), true);
    assert.equal(await openOnLoad("phone-opened", false, "true"), true);
    assert.equal(await openOnLoad("desktop-closed", true, "false"), false);
  } finally {
    for (const [key, descriptor] of saved) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});
