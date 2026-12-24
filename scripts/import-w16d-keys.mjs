// 一次性导入用户已有上游密钥，绝不打印值 / One-shot import of existing upstream keys; never print values.

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
export function compatibilityKeys(text, only = null) {
  const lines = text.split(/\r?\n/);
  const start = lines.findIndex((l) => /^\s*openai-compatibility:\s*$/.test(l));
  if (start < 0) throw new Error("openai-compatibility section missing");
  const indent = lines[start].search(/\S/);
  const entries = [];
  let entry = null;
  const scalar = (s) => {
    s = s.trim();
    if (s.startsWith('"')) return JSON.parse(s);
    if (s.startsWith("'")) return s.slice(1, -1).replaceAll("''", "'");
    return s.replace(/\s+#.*$/, "").trim();
  };
  for (const line of lines.slice(start + 1)) {
    if (line.trim() && !line.trim().startsWith("#") && line.search(/\S/) <= indent) break;
    const base = line.match(/^(\s*)-\s*base-url:\s*(.*)$/);
    if (base) {
      entry = { url: scalar(base[2]), indent: base[1].length, key: null };
      entries.push(entry);
      continue;
    }
    if (!entry) continue;
    const key = line.match(/^\s*-?\s*api-key:\s*(.*)$/);
    if (key && !entry.key) entry.key = scalar(key[1]);
  }
  const urls = {
    WORKBUDDY: "http://127.0.0.1:8788/v1",
    DEEPSEEK: "https://api.deepseek.com",
    COMMAND: "https://api.commandcode.ai/provider/v1",
    MOYUU: "https://moyuu.cc/v1",
  };
  if (only && !Object.hasOwn(urls, only.toUpperCase())) throw new Error("Unknown provider");
  return Object.fromEntries(
    Object.entries(urls)
      .filter(([id]) => !only || id === only.toUpperCase())
      .map(([id, url]) => {
        const candidates = entries.filter((e) => e.url.replace(/\/$/, "") === url && e.key);
        const key = candidates.at(-1)?.key;
        if (!key) throw new Error("Missing upstream for HARNESS_KEY_" + id);
        return ["HARNESS_KEY_" + id, key];
      }),
  );
}
if (process.argv[1] && fileURLToPath(import.meta.url) === fs.realpathSync(process.argv[1])) {
  try {
    const args = process.argv.slice(2);
    const index = args.indexOf("--only");
    let only = null;
    if (index >= 0) {
      if (!args[index + 1]) throw new Error("Missing provider");
      only = args[index + 1];
      args.splice(index, 2);
    }
    if (args.length > 1 || args.some((a) => a.startsWith("--"))) throw new Error("Invalid arguments");
    const keys = compatibilityKeys(
      fs.readFileSync(args[0] ?? join(homedir(), "tools", "cliproxyapi", "config.yaml"), "utf8"),
      only,
    );
    const ps =
      "$ErrorActionPreference='Stop'; $x=[Console]::In.ReadToEnd()|ConvertFrom-Json; $x.PSObject.Properties | ForEach-Object { [Environment]::SetEnvironmentVariable($_.Name,[string]$_.Value,'User') }";
    const r = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", ps], {
      input: JSON.stringify(keys),
      encoding: "utf8",
      windowsHide: true,
    });
    if (r.status !== 0) throw new Error("User environment import failed");
    if (!only || only.toLowerCase() === "workbuddy") {
      const path = await import("node:path");
      const os = await import("node:os");
      const configPath = path.join(os.homedir(), ".harness", "config.json");
      const raw = fs.readFileSync(configPath, "utf8");
      const config = JSON.parse(raw);
      const backup = configPath + ".bak-workbuddy-import";
      if (!fs.existsSync(backup)) fs.writeFileSync(backup, raw);
      config.providers ??= [];
      if (!config.providers.some((p) => p.id === "workbuddy"))
        config.providers.push({
          id: "workbuddy",
          kind: "chat_completions",
          base_url: "http://127.0.0.1:8788/v1",
          api_key_env: "HARNESS_KEY_WORKBUDDY",
          models: ["deepseek-v4.1-flash"],
        });
      fs.writeFileSync(configPath, JSON.stringify(config, null, 2) + "\n");
    }
    console.log("已写入 / Written: " + Object.keys(keys).join(", "));
  } catch {
    console.error("密钥导入失败（未输出密钥）/ Key import failed (no secrets printed)");
    process.exitCode = 1;
  }
}
