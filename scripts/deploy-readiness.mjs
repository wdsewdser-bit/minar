// Offline status inspection only. Never probe a model or log catalog contents.
import { setTimeout as delay } from "node:timers/promises";

export async function waitForClaude(call, wait = delay) {
  // Independent of the outer smoke deadline (which also bounds the RPC).
  for (let poll = 0; poll < 80; ++poll) {
    const catalog = await call("provider.list");
    const providers = catalog?.items?.filter((p) => p.kind?.startsWith("claude"));
    if (!providers?.length) throw new Error("No Claude bridge configured");
    if (providers.some((p) => p.available === true && p.claude_self_check === true)) return;
    if (providers.every((p) => p.claude_self_check === false)) throw new Error("Claude startup self-check failed");
    if (providers.every((p) => !Object.hasOwn(p, "claude_self_check")))
      throw new Error("Release does not report Claude startup self-check");
    await wait(500);
  }
  throw new Error("Claude bridge not ready within 40s");
}
