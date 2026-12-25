/** Import this before the page: it gives the page of this process its Chinese texts. */
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: (name: string) => (name === "minar.language" ? "zh" : null), setItem() {}, removeItem() {} },
});
