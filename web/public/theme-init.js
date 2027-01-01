// Applies the saved theme and language before the first paint, so that the page does not flash in another one.
// This is a file of its own because the content security policy allows no inline scripts.
try {
  // Releases before 1.0 saved these as harness.*, see src/lib/stored.ts.
  var saved = function (name) {
    return localStorage.getItem("minar." + name) || localStorage.getItem("harness." + name);
  };
  if (saved("language") === "zh") document.documentElement.lang = "zh-CN";
  var theme = saved("theme") || "dark";
  if (theme === "system") theme = matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  if (/^(light|dark|charcoal)$/.test(theme)) document.documentElement.dataset.theme = theme;
  var accent = saved("accent");
  if (/^(teal|indigo|terra|graphite|palette)$/.test(accent)) document.documentElement.dataset.accent = accent;
  var skin = saved("skin");
  if (/^(classic|claude|chatgpt)$/.test(skin)) document.documentElement.dataset.skin = skin;
} catch (e) {}
