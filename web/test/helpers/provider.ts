import type { ProviderStatus } from "../../src/rpc/wire.ts";

/** What the server says about a provider that is set up and works. */
export const provider = (fields: Partial<ProviderStatus> = {}): ProviderStatus => ({
  provider_id: "x",
  kind: "chat_completions",
  base_url: "https://x.example/v1",
  api_key_env: "X_KEY",
  key_set: true,
  available: true,
  reason: "已连通 / Reachable",
  checked_at_ms: 1,
  models: [],
  models_source: "api",
  ...fields,
});
