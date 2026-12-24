// Control-plane discovery only: no prompt is submitted and no conversation is billed.
import path from "node:path";
import { fileURLToPath } from "node:url";
import { claudeChannel, claudeProcessEnv, INTERACTIVE, SDK_HARNESS } from "./channel.mjs";
import { checkInteractiveCli } from "./selfcheck.mjs";
export async function supportedModels(channel = claudeChannel()) {
  if (channel === INTERACTIVE) throw new Error("交互式 CLI 无动态模型探测；使用标注的静态列表，不调用 SDK。");
  const { query } = await import("@anthropic-ai/claude-agent-sdk");
  let release;
  const gate = new Promise((r) => {
    release = r;
  });
  // biome-ignore lint/correctness/useYield: the input stays open and never sends a message
  const input = (async function* () {
    await gate;
  })();
  const abortController = new AbortController();
  const session = query({
    prompt: input,
    options: {
      cwd: process.cwd(),
      tools: [],
      settingSources: [],
      strictMcpConfig: true,
      abortController,
      ...(channel === SDK_HARNESS ? { env: claudeProcessEnv(process.env, channel) } : {}),
    },
  });
  const timer = setTimeout(() => abortController.abort(), 12000);
  try {
    return await session.supportedModels();
  } finally {
    clearTimeout(timer);
    release();
    session.close();
  }
}
function isEntryModule(argv1, moduleUrl) {
  if (!argv1) return false;
  const a = path.resolve(argv1);
  const b = path.resolve(fileURLToPath(moduleUrl));
  return process.platform === "win32" ? a.toLowerCase() === b.toLowerCase() : a === b;
}
if (isEntryModule(process.argv[1], import.meta.url)) {
  if (claudeChannel() === INTERACTIVE && process.argv[2] === "--interactive-status") {
    const report = await checkInteractiveCli();
    console.log(JSON.stringify({ available: report.available, reason: report.error ?? null }));
  } else {
    try {
      console.log(JSON.stringify(await supportedModels()));
    } catch (err) {
      console.error(claudeChannel() === INTERACTIVE ? err.message : "Claude model discovery unavailable");
      process.exitCode = 1;
    }
  }
}
