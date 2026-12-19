// 首帧前应用主题，避免闪烁 / Apply the saved theme before first paint.
// 外置脚本以满足 CSP script-src 'self' / External file so CSP script-src 'self' allows it.
try {
  var t = localStorage.getItem("harness.theme") || "dark";
  if (t === "system") t = matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  if (t === "light" || t === "dark" || t === "charcoal") document.documentElement.dataset.theme = t;
  var a = localStorage.getItem("harness.accent");
  if (a === "teal" || a === "indigo" || a === "terra" || a === "graphite") document.documentElement.dataset.accent = a;
} catch (e) {}
